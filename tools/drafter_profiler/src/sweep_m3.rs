//! Sampled-decoding draft proposal sweep: evaluates a `(tau_d, q_top_p)` proposal-temperature and
//! nucleus grid over existing Sun et al. (ICLR 2025) Block Verification (`mini_bv.zig`,
//! recursively clipped prefix weights) and Leviathan token-level acceptance, plus the exact
//! `1 - TVD` coupling view. This is a proposal-parameter sweep over existing Block Verification,
//! NOT a new verifier algorithm.

use crate::format::*;
use crate::json_out::J;
use crate::passes::{auc, div, parallel, reached, Rng};

pub const TAUS: [f64; 7] = [0.40, 0.50, 0.55, 0.60, 0.65, 0.70, 0.80];
pub const QS: [f64; 6] = [0.80, 0.85, 0.90, 0.95, 0.99, 1.00];
/// A proposal temperature/nucleus change is a GO only if it lifts block E[L] by this much
/// (and is not blocked by the teacher-forced multi-slot guard).
pub const M3_GO_PCT: f64 = 5.0;
/// Paired Common-Random-Number Monte-Carlo draft chains per round across all grid cells.
pub const N_MC: usize = 128;

/// Tolerance for matching DPRF `f32` header `(temp_target, top_p_target)` to a `(TAUS, QS)` cell.
const GRID_MATCH_EPS: f64 = 1e-6;

/// One slot's top-k list with its target law (stock temperature and nucleus) aligned to records.
pub struct Law {
    p: [f64; MAX_TOPK],
    /// Records with a draft log-prob, best first.
    ord_d: [u8; MAX_TOPK],
    nd: usize,
}

fn sort_desc(arr: &mut [u8], key: impl Fn(u8) -> f32) {
    for i in 1..arr.len() {
        let v = arr[i];
        let mut j = i;
        while j > 0 && key(arr[j - 1]) < key(v) {
            arr[j] = arr[j - 1];
            j -= 1;
        }
        arr[j] = v;
    }
}

impl Law {
    /// `None` when the list is empty or no record carries a target log-prob.
    pub fn new(tk: &[TopKRec], tt: f64, pt: f64) -> Option<Law> {
        let n = tk.len();
        if n == 0 || n > MAX_TOPK {
            return None;
        }
        let mut l = Law {
            p: [0.0; MAX_TOPK],
            ord_d: [0; MAX_TOPK],
            nd: 0,
        };
        let (mut toks, mut ord_t, mut w) = ([0u32; MAX_TOPK], [0u8; MAX_TOPK], [0.0; MAX_TOPK]);
        let mut nt = 0usize;
        for i in 0..n {
            toks[i] = tk[i].tok_id;
            // only the first record of a token counts
            if toks[..i].contains(&toks[i]) {
                continue;
            }
            if tk[i].target_logp_t1.is_finite() {
                ord_t[nt] = i as u8;
                nt += 1;
            }
            if tk[i].draft_logp_t1.is_finite() {
                l.ord_d[l.nd] = i as u8;
                l.nd += 1;
            }
        }
        if nt == 0 {
            return None;
        }
        sort_desc(&mut ord_t[..nt], |i| tk[i as usize].target_logp_t1);
        if tt > 0.0 {
            let max_t = tk[ord_t[0] as usize].target_logp_t1 as f64;
            let mut tot = 0.0;
            for &rec in &ord_t[..nt] {
                // weights stay indexed by record, so sorting `ord_t` cannot detach them
                let v = ((tk[rec as usize].target_logp_t1 as f64 - max_t) / tt).exp();
                w[rec as usize] = v;
                tot += v;
            }
            let mut cut = nt - 1;
            let mut cum = 0.0;
            for (c, &rec) in ord_t[..nt].iter().enumerate() {
                cum += w[rec as usize];
                if cum >= pt * tot {
                    cut = c;
                    break;
                }
            }
            let norm: f64 = ord_t[..=cut].iter().map(|&rec| w[rec as usize]).sum();
            if norm > 0.0 && norm.is_finite() {
                for &rec in &ord_t[..=cut] {
                    l.p[rec as usize] = w[rec as usize] / norm;
                }
            }
        } else {
            l.p[ord_t[0] as usize] = 1.0;
        }
        sort_desc(&mut l.ord_d[..l.nd], |i| tk[i as usize].draft_logp_t1);
        Some(l)
    }

    /// Unnormalized draft weights at `tau` in `ord_d` order (shifted by max logp for stability).
    fn draft_weights(&self, tk: &[TopKRec], tau: f64) -> ([f64; MAX_TOPK], f64) {
        let mut w = [0.0; MAX_TOPK];
        if self.nd == 0 {
            return (w, 0.0);
        }
        let max_d = tk[self.ord_d[0] as usize].draft_logp_t1 as f64;
        let mut tot = 0.0;
        for c in 0..self.nd {
            let v = ((tk[self.ord_d[c] as usize].draft_logp_t1 as f64 - max_d) / tau).exp();
            w[c] = v;
            tot += v;
        }
        (w, tot)
    }

    /// Smallest nucleus prefix holding `top_p` of `tot`, returning `(cut, norm)`.
    fn nucleus(&self, w: &[f64; MAX_TOPK], tot: f64, top_p: f64) -> (usize, f64) {
        let mut cut = self.nd.saturating_sub(1);
        let mut cum = 0.0;
        for c in 0..self.nd {
            cum += w[c];
            if cum >= top_p * tot {
                cut = c;
                break;
            }
        }
        (cut, cum)
    }

    /// Leviathan acceptance `sum_v min(P(v), Q(v))` from precomputed `(w, cut, norm)`.
    fn acceptance_from(&self, w: &[f64; MAX_TOPK], cut: usize, norm: f64) -> f64 {
        if self.nd == 0 || norm <= 0.0 || !norm.is_finite() {
            return 0.0;
        }
        (0..=cut)
            .map(|c| self.p[self.ord_d[c] as usize].min(w[c] / norm))
            .sum()
    }

    /// Leviathan acceptance: the overlap sum_v min(P(v), Q(v)) over the stored support.
    pub fn acceptance(&self, tk: &[TopKRec], tau: f64, top_p: f64) -> f64 {
        if self.nd == 0 {
            return 0.0;
        }
        let (w, tot) = self.draft_weights(tk, tau);
        let (cut, norm) = self.nucleus(&w, tot, top_p);
        self.acceptance_from(&w, cut, norm)
    }

    /// One token drawn from Q using a pre-drawn CRN uniform `u in [0, 1)` as `(record, Q(token))`.
    fn draw_u(&self, w: &[f64; MAX_TOPK], cut: usize, norm: f64, u: f64) -> Option<(usize, f64)> {
        if self.nd == 0 || norm <= 0.0 || !norm.is_finite() {
            return None;
        }
        let mut x = u * norm;
        for c in 0..=cut {
            if x < w[c] {
                return Some((self.ord_d[c] as usize, w[c] / norm));
            }
            x -= w[c];
        }
        Some((self.ord_d[cut] as usize, w[cut] / norm))
    }
}

/// Leviathan acceptance of one top-k list. `Some(0.0)` when the draft has no mass.
pub fn leviathan(tk: &[TopKRec], tt: f64, pt: f64, tau: f64, top_p: f64) -> Option<f64> {
    Law::new(tk, tt, pt).map(|l| l.acceptance(tk, tau, top_p))
}

/// Exact Sun et al. (ICLR 2025) Block Verification prefix weight recursion matching production
/// `mini_bv.zig`: `pr[i] = min(pr[i - 1] * p_i / q_i, 1.0)`.
///
/// Clipping at EVERY step prevents banking surplus `p_i / q_i > 1` into later slots, which is
/// impossible under lossless 1-token residual verification.
#[inline]
fn bv_next_pr(prev_pr: f64, p_i: f64, q_i: f64) -> f64 {
    if q_i > 0.0 && q_i.is_finite() && p_i > 0.0 && p_i.is_finite() {
        (prev_pr * (p_i / q_i)).min(1.0)
    } else {
        0.0
    }
}

/// One sampled draft chain under exact Sun et al. (ICLR 2025) Block Verification (`mini_bv.zig`),
/// evaluated strictly over a round's own valid reached slots using pre-drawn CRN uniforms `u`.
fn chain_crn(
    own: &[Law],
    w_tau: &[[f64; MAX_TOPK]],
    cuts: &[usize],
    norms: &[f64],
    u: &[f64],
) -> f64 {
    let (mut cur, mut len) = (1.0, 0.0);
    for j in 0..own.len() {
        let Some((i, q_i)) = own[j].draw_u(&w_tau[j], cuts[j], norms[j], u[j]) else {
            break;
        };
        cur = bv_next_pr(cur, own[j].p[i], q_i);
        len += cur;
        if cur == 0.0 {
            break;
        }
    }
    len
}

fn grid_cell(tt: f64, pt: f64) -> Option<(usize, usize)> {
    let ti = TAUS
        .iter()
        .position(|&x| (x - tt).abs() <= GRID_MATCH_EPS)?;
    let qi = QS.iter().position(|&x| (x - pt).abs() <= GRID_MATCH_EPS)?;
    Some((ti, qi))
}

struct PartAcc {
    blk: [[f64; QS.len()]; TAUS.len()],
    blk_stock: f64,
    lev: [[f64; QS.len()]; TAUS.len()],
    lev_stock: f64,
    slot0: [[f64; QS.len()]; TAUS.len()],
    slot0_stock: f64,
    slot0_cnt: u64,
    reached_slots: u64,
    max_own_depth: usize,
    teacher_forced: bool,
}

impl PartAcc {
    fn new() -> PartAcc {
        PartAcc {
            blk: [[0.0; QS.len()]; TAUS.len()],
            blk_stock: 0.0,
            lev: [[0.0; QS.len()]; TAUS.len()],
            lev_stock: 0.0,
            slot0: [[0.0; QS.len()]; TAUS.len()],
            slot0_stock: 0.0,
            slot0_cnt: 0,
            reached_slots: 0,
            max_own_depth: 0,
            teacher_forced: false,
        }
    }

    fn merge(&mut self, o: PartAcc) {
        for ti in 0..TAUS.len() {
            for qi in 0..QS.len() {
                self.blk[ti][qi] += o.blk[ti][qi];
                self.lev[ti][qi] += o.lev[ti][qi];
                self.slot0[ti][qi] += o.slot0[ti][qi];
            }
        }
        self.blk_stock += o.blk_stock;
        self.lev_stock += o.lev_stock;
        self.slot0_stock += o.slot0_stock;
        self.slot0_cnt += o.slot0_cnt;
        self.reached_slots += o.reached_slots;
        self.max_own_depth = self.max_own_depth.max(o.max_own_depth);
        self.teacher_forced |= o.teacher_forced;
    }
}

/// Evaluate one shard of rounds strictly over each round's own valid reached slots (no `pool[j]`
/// survivorship resampling) with paired Common Random Numbers across all `(tau_d, q_top_p)` cells
/// and off-grid stock.
fn eval_part(t: &Trace, part: &[u32], tt: f64, pt: f64, need_offgrid_stock: bool) -> PartAcc {
    let mut acc = PartAcc::new();
    let mut u_trials = vec![[0.0f64; MAX_K]; N_MC];
    let mut w_tau = vec![[0.0f64; MAX_TOPK]; MAX_K];
    let mut tot_tau = [0.0f64; MAX_K];
    let mut cuts = [0usize; MAX_K];
    let mut norms = [0.0f64; MAX_K];
    let mut own: Vec<Law> = Vec::with_capacity(MAX_K);
    let mut own_pos: Vec<usize> = Vec::with_capacity(MAX_K);

    for &ri in part {
        let r = t.rounds[ri as usize];
        let s = t.slots_of(&r);
        let (k, base) = (r.k_draft as usize, r.slot_offset as usize);
        if s.iter().any(|x| x.slot_flags & S_HAS_TF_CHECK != 0) {
            acc.teacher_forced = true;
        }
        own.clear();
        own_pos.clear();
        // Strictly on-round contiguous reached valid slots: never pull from other rounds'
        // survivor pools (`pool[j]`) and never evaluate unreached `S_AFTER_REJECT` slots.
        for j in 0..k.min(MAX_K) {
            if !reached(s, j) {
                break;
            }
            let pos = base + j;
            match Law::new(t.topk_of(pos), tt, pt) {
                Some(law) => {
                    own.push(law);
                    own_pos.push(pos);
                }
                None => break,
            }
        }
        let depth = own.len();
        if depth == 0 {
            continue;
        }
        acc.reached_slots += depth as u64;
        acc.max_own_depth = acc.max_own_depth.max(depth);
        acc.slot0_cnt += 1;

        // Deterministic per-round CRN sequence shared identically across EVERY grid cell and
        // (when off-grid) stock.
        let mut rng = Rng(0x243F_6A88_85A3_08D3 ^ (ri as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for trial in &mut u_trials {
            for u_j in trial.iter_mut().take(depth) {
                *u_j = rng.f64();
            }
        }

        for (ti, &tau) in TAUS.iter().enumerate() {
            for j in 0..depth {
                let (w, tot) = own[j].draft_weights(t.topk_of(own_pos[j]), tau);
                w_tau[j] = w;
                tot_tau[j] = tot;
            }
            for (qi, &q) in QS.iter().enumerate() {
                let (mut lev_surv, mut lev_el) = (1.0, 0.0);
                for j in 0..depth {
                    let (cut, norm) = own[j].nucleus(&w_tau[j], tot_tau[j], q);
                    cuts[j] = cut;
                    norms[j] = norm;
                    let a_j = own[j].acceptance_from(&w_tau[j], cut, norm);
                    if j == 0 {
                        acc.slot0[ti][qi] += a_j;
                    }
                    lev_surv *= a_j;
                    lev_el += lev_surv;
                }
                acc.lev[ti][qi] += lev_el;
                let mut blk_sum = 0.0;
                for trial in &u_trials {
                    blk_sum += chain_crn(
                        &own,
                        &w_tau[..depth],
                        &cuts[..depth],
                        &norms[..depth],
                        &trial[..depth],
                    );
                }
                acc.blk[ti][qi] += blk_sum;
            }
        }

        if need_offgrid_stock {
            for j in 0..depth {
                let (w, tot) = own[j].draft_weights(t.topk_of(own_pos[j]), tt);
                w_tau[j] = w;
                tot_tau[j] = tot;
            }
            let (mut lev_surv, mut lev_el) = (1.0, 0.0);
            for j in 0..depth {
                let (cut, norm) = own[j].nucleus(&w_tau[j], tot_tau[j], pt);
                cuts[j] = cut;
                norms[j] = norm;
                let a_j = own[j].acceptance_from(&w_tau[j], cut, norm);
                if j == 0 {
                    acc.slot0_stock += a_j;
                }
                lev_surv *= a_j;
                lev_el += lev_surv;
            }
            acc.lev_stock += lev_el;
            let mut blk_sum = 0.0;
            for trial in &u_trials {
                blk_sum += chain_crn(
                    &own,
                    &w_tau[..depth],
                    &cuts[..depth],
                    &norms[..depth],
                    &trial[..depth],
                );
            }
            acc.blk_stock += blk_sum;
        }
    }
    acc
}

/// Sampled coupling from the trace alone: what was accepted against the exact `1 - TVD` ceiling.
/// Null when the trace is greedy or carries no `tvd_exact`.
pub fn coupling(t: &Trace, sel: &[u32]) -> Option<J> {
    let (mut n, mut acc, mut tvd_n, mut tvd) = (0u64, 0u64, 0u64, 0.0);
    for &i in sel {
        let s = t.slots_of(&t.rounds[i as usize]);
        for (j, x) in s.iter().enumerate() {
            if reached(s, j) {
                n += 1;
                acc += u64::from(x.slot_flags & S_ACCEPTED != 0);
                if x.tvd_exact.is_finite() {
                    tvd_n += 1;
                    tvd += 1.0 - x.tvd_exact as f64;
                }
            }
        }
    }
    (t.hdr.has(F_IS_SAMPLED) && tvd_n > 0).then(|| {
        J::o(vec![
            ("reached_slots", J::U(n)),
            ("accept_pct", J::pct(acc, n)),
            ("mean_1_minus_tvd_pct", div(100.0 * tvd, tvd_n)),
            (
                "coupling_loss_pp",
                J::f(100.0 * tvd / tvd_n as f64 - 100.0 * acc as f64 / n.max(1) as f64),
            ),
        ])
    })
}

fn grid(f: impl Fn(usize, usize) -> f64) -> J {
    J::A(
        TAUS.iter()
            .enumerate()
            .map(|(ti, _)| {
                J::A(
                    QS.iter()
                        .enumerate()
                        .map(|(qi, _)| J::f(f(ti, qi)))
                        .collect(),
                )
            })
            .collect(),
    )
}
fn pick(b: (usize, usize, f64), stock: f64, val_key: &str) -> J {
    let gain_pct = if stock > 0.0 {
        100.0 * (b.2 / stock - 1.0)
    } else {
        f64::NAN
    };
    J::o(vec![
        ("taud", J::f(TAUS[b.0])),
        ("qtopp", J::f(QS[b.1])),
        (val_key, J::f(b.2)),
        ("gain_pct", J::f(gain_pct)),
    ])
}
fn best_of(score: &dyn Fn(usize, usize) -> f64) -> (usize, usize, f64) {
    (0..TAUS.len())
        .flat_map(|ti| (0..QS.len()).map(move |qi| (ti, qi, score(ti, qi))))
        .max_by(|a, b| a.2.total_cmp(&b.2))
        .unwrap_or((0, 0, 0.0))
}

/// The `m3_sweep` view: `(tau_d, q_top_p)` proposal-temperature sweep over existing Sun et al.
/// Block Verification (`mini_bv.zig`, recursively clipped) and Leviathan verification, plus
/// separately reported identifiable Slot-0 exact `1 - TVD`. Null unless the trace carries TopKRec
/// with positive target temperature.
pub fn run(t: &Trace, sel: &[u32], gum: &[(f32, bool)], negent: &[(f32, bool)]) -> Option<J> {
    let h = t.hdr;
    let (tt_raw, pt_raw) = (h.temp_target as f64, h.top_p_target as f64);
    if !(h.has(F_HAS_TOPK) && h.topk_width > 0 && tt_raw > 0.0) {
        return None;
    }
    let stock_cell = grid_cell(tt_raw, pt_raw);
    let (tt, pt) = match stock_cell {
        Some((ti, qi)) => (TAUS[ti], QS[qi]),
        None => (tt_raw, pt_raw),
    };
    let threads = if t.slots.len() >= 32_768 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8)
    } else {
        1
    };
    let mut acc = PartAcc::new();
    for part in parallel(sel.len(), threads, |a, b| {
        eval_part(t, &sel[a..b], tt, pt, stock_cell.is_none())
    }) {
        acc.merge(part);
    }

    let n_rounds = sel.len().max(1) as f64;
    let draws = n_rounds * N_MC as f64;
    let s0_denom = acc.slot0_cnt.max(1) as f64;

    // Read stock directly from the `(t_target, top_p_target)` grid cell whenever it lies on the
    // grid (bit-exact `stock == grid[ti, qi]`), eliminating the phantom 43rd-draw RNG gap.
    let (stock_blk, stock_lev, stock_slot0) = match stock_cell {
        Some((ti, qi)) => (
            acc.blk[ti][qi] / draws,
            acc.lev[ti][qi] / n_rounds,
            acc.slot0[ti][qi] / s0_denom,
        ),
        None => (
            acc.blk_stock / draws,
            acc.lev_stock / n_rounds,
            acc.slot0_stock / s0_denom,
        ),
    };

    let best = best_of(&|ti, qi| acc.blk[ti][qi] / draws);
    let best_lev = best_of(&|ti, qi| acc.lev[ti][qi] / n_rounds);
    let best_slot0 = best_of(&|ti, qi| acc.slot0[ti][qi] / s0_denom);

    let multislot = acc.max_own_depth > 1;
    let multislot_go_refused = acc.teacher_forced && multislot;
    let raw_go = stock_blk > 0.0 && best.2 >= stock_blk * (1.0 + M3_GO_PCT / 100.0);
    let slot0_clears = stock_slot0 > 0.0 && best_slot0.2 >= stock_slot0 * (1.0 + M3_GO_PCT / 100.0);
    let identifiability = if !multislot {
        "slot0_only_identifiable"
    } else if acc.teacher_forced {
        "teacher_forced_multislot_unidentifiable"
    } else {
        "offline_multislot_fixed_prefix_caveat"
    };

    Some(J::o(vec![
        ("mode", J::s("topk_sweep")),
        (
            "sweep_kind",
            J::s("proposal_temperature_sweep_over_existing_block_verification"),
        ),
        (
            "verifier_model",
            J::s("sun_2025_block_verification_recursively_clipped"),
        ),
        ("is_new_verifier", J::B(false)),
        ("crn_paired", J::B(true)),
        ("stock_from_grid_cell", J::B(stock_cell.is_some())),
        ("onround_valid_slots_only", J::B(true)),
        ("teacher_forced_replay", J::B(acc.teacher_forced)),
        ("max_eval_depth", J::U(acc.max_own_depth as u64)),
        ("replay_identifiability", J::s(identifiability)),
        ("tauds", J::A(TAUS.iter().map(|x| J::f(*x)).collect())),
        ("qtopps", J::A(QS.iter().map(|x| J::f(*x)).collect())),
        ("reached_slots", J::U(acc.reached_slots)),
        ("temp_target", J::f(tt)),
        ("top_p_target", J::f(pt)),
        ("n_mc", J::U(N_MC as u64)),
        ("leviathan_EL", grid(|ti, qi| acc.lev[ti][qi] / n_rounds)),
        ("block_EL", grid(|ti, qi| acc.blk[ti][qi] / draws)),
        (
            "stock",
            J::o(vec![
                ("leviathan_EL", J::f(stock_lev)),
                ("block_EL", J::f(stock_blk)),
            ]),
        ),
        ("best", pick(best, stock_blk, "EL")),
        ("leviathan_best", pick(best_lev, stock_lev, "EL")),
        (
            "slot0_exact",
            J::o(vec![
                ("identifiable", J::B(true)),
                ("slots", J::U(acc.slot0_cnt)),
                ("stock_1_minus_tvd", J::f(stock_slot0)),
                (
                    "grid_1_minus_tvd",
                    grid(|ti, qi| acc.slot0[ti][qi] / s0_denom),
                ),
                ("best", pick(best_slot0, stock_slot0, "one_minus_tvd")),
                ("clears_threshold", J::B(slot0_clears)),
            ]),
        ),
        ("empirical", coupling(t, sel).unwrap_or(J::N)),
        (
            "gumbel_auc",
            if gum.is_empty() && negent.is_empty() {
                J::N
            } else {
                J::o(vec![
                    ("gumbel_margin", auc(gum).map_or(J::N, J::f)),
                    ("neg_entropy_draft", auc(negent).map_or(J::N, J::f)),
                ])
            },
        ),
        ("go_threshold_pct", J::f(M3_GO_PCT)),
        ("multislot_go_refused", J::B(multislot_go_refused)),
        (
            "go_refused_reason",
            if multislot_go_refused {
                J::s("multi-slot GO refused on teacher-forced replay: slots >= 1 use fixed gold-trajectory target laws rather than counterfactual on-path laws; inspect slot0_exact or run live on-path A/B")
            } else {
                J::N
            },
        ),
        ("go", J::B(!multislot_go_refused && raw_go)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;

    fn mk_topk2(p: [f64; 2], q: [f64; 2]) -> [TopKRec; 2] {
        [
            TopKRec {
                tok_id: 10,
                target_logp_t1: p[0].ln() as f32,
                draft_logp_t1: q[0].ln() as f32,
            },
            TopKRec {
                tok_id: 20,
                target_logp_t1: p[1].ln() as f32,
                draft_logp_t1: q[1].ln() as f32,
            },
        ]
    }

    fn mk_trace(
        tt: f32,
        pt: f32,
        k: usize,
        topk_width: usize,
        round_specs: &[(usize, Vec<TopKRec>, u8)],
    ) -> Trace<'static> {
        let n = round_specs.len();
        let mut rounds = Vec::with_capacity(n);
        let mut slots = Vec::with_capacity(n * k);
        let mut topk = Vec::with_capacity(n * k * topk_width);
        for (ri, (ka, tk, extra_flags)) in round_specs.iter().enumerate() {
            assert_eq!(tk.len(), k * topk_width);
            rounds.push(RoundRec {
                prompt_id: (ri % 8) as u32,
                anchor_pos: 100 + ri as u32,
                slot_offset: (ri * k) as u32,
                k_draft: k as u16,
                k_accepted: *ka as u16,
                prompt_len: 100,
                ..RoundRec::default()
            });
            for j in 0..k {
                let accepted = j < *ka;
                let on_path = j <= *ka;
                let flags = (S_ACCEPTED * u8::from(accepted))
                    | (S_FIRST_REJECT * u8::from(on_path && !accepted))
                    | (S_AFTER_REJECT * u8::from(!on_path))
                    | *extra_flags;
                slots.push(SlotRec {
                    round_idx: ri as u32,
                    draft_tok: 10,
                    target_tok: if accepted { 10 } else { 20 },
                    p_target_tok: f32::NAN,
                    p_draft_tok: f32::NAN,
                    q_draft_tok: f32::NAN,
                    q_target_tok: f32::NAN,
                    entropy_target: f32::NAN,
                    entropy_draft: f32::NAN,
                    tvd_exact: f32::NAN,
                    mid_reject_logit: f32::NAN,
                    gumbel_margin: f32::NAN,
                    slot_idx: j as u16,
                    parent_slot: j as i16 - 1,
                    slot_flags: flags,
                    ..SlotRec::default()
                });
            }
            topk.extend_from_slice(tk);
        }
        Trace {
            hdr: Header {
                magic: *b"DPRF",
                version: VERSION,
                flags: F_HAS_TOPK | F_IS_SAMPLED,
                endian_bom: BOM,
                header_bytes: HEADER_BYTES as u32,
                vocab_size: 100,
                n_prompts: 8,
                hw_profile_id: 1,
                max_k: k as u16,
                topk_width: topk_width as u16,
                temp_target: tt,
                top_p_target: pt,
                temp_draft: tt,
                top_p_draft: pt,
                n_rounds: n as u64,
                n_slots: (n * k) as u64,
                ..Header::default()
            },
            rounds: Cow::Owned(rounds),
            slots: Cow::Owned(slots),
            topk: Some(Cow::Owned(topk)),
            spans: Cow::Owned(Vec::new()),
            prompt_toks: Cow::Owned(Vec::new()),
            custom_v: None,
            truncated_tail_bytes: 0,
            streaming: false,
        }
    }

    fn grid_val(j: &J, key: &str, ti: usize, qi: usize) -> f64 {
        let J::A(rows) = j.get(key).expect("grid key") else {
            panic!("{key} not array");
        };
        let J::A(cols) = &rows[ti] else {
            panic!("row not array");
        };
        cols[qi].num().expect("cell number")
    }

    #[test]
    fn two_slot_counterexample_matches_exact_mini_bv_1_04() {
        // Explicit 2-slot counterexample:
        // P0 = [0.8, 0.2], Q0 = [0.4, 0.6]; P1 = [0.4, 0.6], Q1 = [0.8, 0.2].
        // Exact recursively clipped mini_bv.zig gives E[L] = 1.04 (TV = 0).
        // Buggy unclipped banking cur *= p/q gives E[L] = 1.20 (+15.38% inflation, TV = 0.24).
        let p0 = [0.8, 0.2];
        let q0 = [0.4, 0.6];
        let p1 = [0.4, 0.6];
        let q1 = [0.8, 0.2];

        // 1. Exact enumeration over all 4 draft paths using bv_next_pr.
        let mut exact_el = 0.0;
        let mut buggy_unclipped_el = 0.0;
        let mut path_00_len = 0.0;
        for x0 in 0..2 {
            for x1 in 0..2 {
                let prob = q0[x0] * q1[x1];
                let pr1 = bv_next_pr(1.0, p0[x0], q0[x0]);
                let pr2 = bv_next_pr(pr1, p1[x1], q1[x1]);
                let len = pr1 + pr2;
                if x0 == 0 && x1 == 0 {
                    path_00_len = len;
                }
                exact_el += prob * len;

                let r1 = p0[x0] / q0[x0];
                let r2 = r1 * (p1[x1] / q1[x1]);
                buggy_unclipped_el += prob * (r1.min(1.0) + r2.min(1.0));
            }
        }
        assert!(
            (path_00_len - 1.5).abs() < 1e-12,
            "path (0,0) must clip pr1=1.0 then pr2=0.5 (sum 1.5, not unclipped 2.0): got {path_00_len}"
        );
        assert!(
            (exact_el - 1.04).abs() < 1e-12,
            "exact mini_bv E[L] must be 1.04, got {exact_el}"
        );
        assert!(
            (buggy_unclipped_el - 1.20).abs() < 1e-12,
            "buggy unclipped reference is 1.20, got {buggy_unclipped_el}"
        );

        // Exact enumeration of 2-slot output distribution on (y0, y1):
        // Verify exact mini_bv (using bv_next_pr + residual mass h_1) achieves TV <= 1e-15,
        // while realizing unclipped min(1, R_j) with 1-token residual corrupts TV by 0.24.
        let mut p_tgt = [[0.0; 2]; 2];
        for y0 in 0..2 {
            for y1 in 0..2 {
                p_tgt[y0][y1] = p0[y0] * p1[y1];
            }
        }
        let residual = |p: [f64; 2], q: [f64; 2], scale: f64| -> ([f64; 2], f64) {
            let r = [
                (scale * p[0] - q[0]).max(0.0),
                (scale * p[1] - q[1]).max(0.0),
            ];
            let s = r[0] + r[1];
            if s > 0.0 {
                ([r[0] / s, r[1] / s], s)
            } else {
                (p, 0.0)
            }
        };
        let (res0, _) = residual(p0, q0, 1.0);
        let mut p_bv = [[0.0; 2]; 2];
        let mut p_unclipped = [[0.0; 2]; 2];
        for x0 in 0..2 {
            for x1 in 0..2 {
                let q_path = q0[x0] * q1[x1];
                // Exact mini_bv
                let pr1 = bv_next_pr(1.0, p0[x0], q0[x0]);
                let pr2 = bv_next_pr(pr1, p1[x1], q1[x1]);
                let (res1_bv, r1_mass) = residual(p1, q1, pr1);
                let den = r1_mass + 1.0 - pr1;
                let h1 = if den > 0.0 {
                    (r1_mass / den).min(1.0)
                } else {
                    0.0
                };
                let h2 = pr2;
                let p_t2 = h2;
                let p_t1 = (1.0 - h2) * h1;
                let p_t0 = (1.0 - h2) * (1.0 - h1);
                p_bv[x0][x1] += q_path * p_t2;
                for y1 in 0..2 {
                    p_bv[x0][y1] += q_path * p_t1 * res1_bv[y1];
                }
                for y0 in 0..2 {
                    for y1 in 0..2 {
                        p_bv[y0][y1] += q_path * p_t0 * res0[y0] * p1[y1];
                    }
                }
                // Buggy unclipped banking with 1-token residual
                let u1 = (p0[x0] / q0[x0]).min(1.0);
                let u2 = ((p0[x0] / q0[x0]) * (p1[x1] / q1[x1])).min(1.0);
                let (res1_u, _) = residual(p1, q1, u1);
                let u_t2 = u2;
                let u_t1 = (1.0 - u2) * u1;
                let u_t0 = (1.0 - u2) * (1.0 - u1);
                p_unclipped[x0][x1] += q_path * u_t2;
                for y1 in 0..2 {
                    p_unclipped[x0][y1] += q_path * u_t1 * res1_u[y1];
                }
                for y0 in 0..2 {
                    for y1 in 0..2 {
                        p_unclipped[y0][y1] += q_path * u_t0 * res0[y0] * p1[y1];
                    }
                }
            }
        }
        let tv = |a: [[f64; 2]; 2], b: [[f64; 2]; 2]| -> f64 {
            0.5 * (0..2)
                .flat_map(|i| (0..2).map(move |j| (a[i][j] - b[i][j]).abs()))
                .sum::<f64>()
        };
        let tv_bv = tv(p_bv, p_tgt);
        let tv_unclipped = tv(p_unclipped, p_tgt);
        assert!(
            tv_bv <= 1e-15,
            "exact mini_bv TV must be <= 1e-15, got {tv_bv}"
        );
        assert!(
            (tv_unclipped - 0.24).abs() < 1e-12,
            "unclipped 1-token residual TV corruption must be 0.24, got {tv_unclipped}"
        );

        // 2. End-to-end sweep_m3::run verification on a 200-round trace (200 * 128 = 25,600 trials).
        let mut tk_round = Vec::with_capacity(4);
        tk_round.extend_from_slice(&mk_topk2(p0, q0));
        tk_round.extend_from_slice(&mk_topk2(p1, q1));
        let specs: Vec<_> = (0..200).map(|_| (2usize, tk_round.clone(), 0u8)).collect();
        let t = mk_trace(1.0, 1.0, 2, 2, &specs);
        let sel: Vec<u32> = (0..200).collect();
        let rep = run(&t, &sel, &[], &[]).expect("m3_sweep present");
        let stock_blk = rep
            .get("stock")
            .unwrap()
            .get("block_EL")
            .unwrap()
            .num()
            .unwrap();
        assert!(
            (stock_blk - 1.04).abs() < 0.015,
            "sweep_m3 stock.block_EL must converge to exact 1.04 (not buggy 1.20): got {stock_blk}"
        );
        let slot0_stock = rep
            .get("slot0_exact")
            .unwrap()
            .get("stock_1_minus_tvd")
            .unwrap()
            .num()
            .unwrap();
        assert!(
            (slot0_stock - 0.6).abs() < 1e-6,
            "exact slot-0 1 - TVD of [0.8,0.2] vs [0.4,0.6] is 0.6, got {slot0_stock}"
        );
    }

    #[test]
    fn stock_is_bit_exact_with_target_grid_cell() {
        // Test DPRF f32 storage of (0.70, 0.95) -> grid[5][3] and (0.60, 0.90) -> grid[3][2].
        let tk4 = |p: [f64; 4], q: [f64; 4]| -> Vec<TopKRec> {
            (0..4)
                .map(|i| TopKRec {
                    tok_id: 100 + i as u32,
                    target_logp_t1: p[i].ln() as f32,
                    draft_logp_t1: q[i].ln() as f32,
                })
                .collect()
        };
        let mut tk_round = Vec::new();
        tk_round.extend(tk4([0.50, 0.25, 0.15, 0.10], [0.30, 0.35, 0.20, 0.15]));
        tk_round.extend(tk4([0.15, 0.55, 0.20, 0.10], [0.40, 0.25, 0.20, 0.15]));
        tk_round.extend(tk4([0.45, 0.30, 0.15, 0.10], [0.20, 0.45, 0.25, 0.10]));
        let specs: Vec<_> = (0..64).map(|_| (3usize, tk_round.clone(), 0u8)).collect();
        let sel: Vec<u32> = (0..64).collect();

        for (tt, pt, ti, qi) in [(0.70f32, 0.95f32, 5usize, 3usize), (0.60, 0.90, 3, 2)] {
            let t = mk_trace(tt, pt, 3, 4, &specs);
            let rep = run(&t, &sel, &[], &[]).expect("m3_sweep present");
            assert_eq!(rep.get("stock_from_grid_cell"), Some(&J::B(true)));

            let stock_blk = rep
                .get("stock")
                .unwrap()
                .get("block_EL")
                .unwrap()
                .num()
                .unwrap();
            let cell_blk = grid_val(&rep, "block_EL", ti, qi);
            assert_eq!(
                stock_blk.to_bits(),
                cell_blk.to_bits(),
                "stock.block_EL ({stock_blk}) must be bit-exact with block_EL[{ti}][{qi}] ({cell_blk})"
            );

            let stock_lev = rep
                .get("stock")
                .unwrap()
                .get("leviathan_EL")
                .unwrap()
                .num()
                .unwrap();
            let cell_lev = grid_val(&rep, "leviathan_EL", ti, qi);
            assert_eq!(
                stock_lev.to_bits(),
                cell_lev.to_bits(),
                "stock.leviathan_EL must be bit-exact with leviathan_EL[{ti}][{qi}]"
            );

            let s0 = rep.get("slot0_exact").unwrap();
            let stock_s0 = s0.get("stock_1_minus_tvd").unwrap().num().unwrap();
            let cell_s0 = grid_val(s0, "grid_1_minus_tvd", ti, qi);
            assert_eq!(
                stock_s0.to_bits(),
                cell_s0.to_bits(),
                "slot0 stock must be bit-exact with slot0 grid[{ti}][{qi}]"
            );
        }
    }

    #[test]
    fn paired_crn_flat_null_surface_has_zero_noise_and_zero_false_go() {
        // Uniform 2-token draft Q = [0.5, 0.5] is invariant across ALL 42 (tau_d, q_top_p) cells
        // (since 0.5 < min(QS) = 0.80, both tokens stay in nucleus with equal weight 0.5).
        // Meanwhile P is asymmetric and stochastic across 3 slots. Under paired CRN, every cell
        // must match stock bit-for-bit with 0.0 noise and 0 false GO.
        const { assert!(N_MC >= 128) };
        let mut tk_round = Vec::new();
        tk_round.extend_from_slice(&mk_topk2([0.85, 0.15], [0.5, 0.5]));
        tk_round.extend_from_slice(&mk_topk2([0.25, 0.75], [0.5, 0.5]));
        tk_round.extend_from_slice(&mk_topk2([0.70, 0.30], [0.5, 0.5]));

        for n_rounds in [16usize, 48, 128] {
            let specs: Vec<_> = (0..n_rounds)
                .map(|_| (3usize, tk_round.clone(), 0u8))
                .collect();
            let t = mk_trace(0.70, 0.95, 3, 2, &specs);
            let sel: Vec<u32> = (0..n_rounds as u32).collect();
            let rep = run(&t, &sel, &[], &[]).expect("m3_sweep present");
            assert_eq!(rep.get("crn_paired"), Some(&J::B(true)));
            assert_eq!(rep.get("n_mc"), Some(&J::U(N_MC as u64)));

            let stock_blk = rep
                .get("stock")
                .unwrap()
                .get("block_EL")
                .unwrap()
                .num()
                .unwrap();
            for ti in 0..TAUS.len() {
                for qi in 0..QS.len() {
                    let cell = grid_val(&rep, "block_EL", ti, qi);
                    assert_eq!(
                        cell.to_bits(),
                        stock_blk.to_bits(),
                        "flat null cell [{ti}][{qi}] ({cell}) drifted from stock ({stock_blk})"
                    );
                }
            }
            let gain = rep
                .get("best")
                .unwrap()
                .get("gain_pct")
                .unwrap()
                .num()
                .unwrap();
            assert_eq!(
                gain, 0.0,
                "flat null gain_pct must be exact 0.0, got {gain}"
            );
            assert_eq!(
                rep.get("go"),
                Some(&J::B(false)),
                "flat null surface must never trigger false GO"
            );
        }
    }

    #[test]
    fn no_pool_survivorship_inflation() {
        // 1 easy survivor round (k_accepted = 3, P = Q = [0.5, 0.5] on all 3 slots -> E[L] = 3.0)
        // + 99 hard rounds (k_accepted = 0, ONLY slot 0 reached with P=[0.8,0.2], Q=[0.2,0.8]
        // -> exact 1 - TVD = 0.4). Even though unreached S_AFTER_REJECT slots 1..2 carry P=Q
        // poison records, neither pool[j] nor S_AFTER_REJECT may inflate hard rounds.
        let easy_slot = mk_topk2([0.5, 0.5], [0.5, 0.5]);
        let hard_slot0 = mk_topk2([0.8, 0.2], [0.2, 0.8]);

        let mut easy_round = Vec::new();
        for _ in 0..3 {
            easy_round.extend_from_slice(&easy_slot);
        }
        let mut hard_round = Vec::new();
        hard_round.extend_from_slice(&hard_slot0);
        // Poison unreached S_AFTER_REJECT slots 1..2 with perfect P == Q: must NOT be evaluated.
        hard_round.extend_from_slice(&easy_slot);
        hard_round.extend_from_slice(&easy_slot);

        let mut specs = Vec::with_capacity(100);
        specs.push((3usize, easy_round, 0u8));
        for _ in 0..99 {
            specs.push((0usize, hard_round.clone(), 0u8));
        }

        let t = mk_trace(1.0, 1.0, 3, 2, &specs);
        let sel: Vec<u32> = (0..100).collect();
        let rep = run(&t, &sel, &[], &[]).expect("m3_sweep present");
        assert_eq!(rep.get("onround_valid_slots_only"), Some(&J::B(true)));
        assert_eq!(rep.get("reached_slots"), Some(&J::U(3 + 99)));

        // Exact on-round expectation: (1 * 3.0 + 99 * 0.4) / 100 = 0.426.
        // Old pool[j] survivorship bug inflated this to ~1.22 (nearly 3x!).
        let want = (3.0 + 99.0 * 0.4) / 100.0;
        let stock_lev = rep
            .get("stock")
            .unwrap()
            .get("leviathan_EL")
            .unwrap()
            .num()
            .unwrap();
        let stock_blk = rep
            .get("stock")
            .unwrap()
            .get("block_EL")
            .unwrap()
            .num()
            .unwrap();
        assert!(
            (stock_lev - want).abs() < 1e-6,
            "on-round leviathan_EL must be {want}, got {stock_lev}"
        );
        assert!(
            (stock_blk - want).abs() < 0.015,
            "on-round block_EL must be ~{want} (no pool[j] survivorship inflation), got {stock_blk}"
        );
    }

    #[test]
    fn teacher_forced_multislot_go_guard_refuses_go_and_reports_slot0() {
        // Construct a trace where draft Q is far too flat at tau=0.70 relative to target P,
        // so sharpening to tau=0.40 lifts both block_EL and slot0 1-TVD by >> +5%.
        let p = [0.92, 0.08];
        let q = [0.60, 0.40];
        let slot_tk = mk_topk2(p, q);
        let mut tk_2slot = Vec::with_capacity(4);
        tk_2slot.extend_from_slice(&slot_tk);
        tk_2slot.extend_from_slice(&slot_tk);

        // 1. Multi-slot (k=2) with S_HAS_TF_CHECK set -> multi-slot GO MUST be refused!
        let specs_tf: Vec<_> = (0..40)
            .map(|_| (2usize, tk_2slot.clone(), S_HAS_TF_CHECK))
            .collect();
        let t_tf = mk_trace(0.70, 0.95, 2, 2, &specs_tf);
        let sel: Vec<u32> = (0..40).collect();
        let rep = run(&t_tf, &sel, &[], &[]).expect("m3_sweep present");

        assert_eq!(rep.get("is_new_verifier"), Some(&J::B(false)));
        assert_eq!(
            rep.get("sweep_kind").and_then(J::str),
            Some("proposal_temperature_sweep_over_existing_block_verification")
        );
        assert_eq!(rep.get("teacher_forced_replay"), Some(&J::B(true)));
        assert_eq!(rep.get("multislot_go_refused"), Some(&J::B(true)));
        assert_eq!(
            rep.get("replay_identifiability").and_then(J::str),
            Some("teacher_forced_multislot_unidentifiable")
        );
        assert!(
            rep.get("go_refused_reason")
                .and_then(J::str)
                .is_some_and(|s| s.contains("teacher-forced")),
            "must include explicit refusal reason"
        );
        let raw_gain = rep
            .get("best")
            .unwrap()
            .get("gain_pct")
            .unwrap()
            .num()
            .unwrap();
        assert!(
            raw_gain > M3_GO_PCT,
            "test setup requires raw gain > {M3_GO_PCT}%, got {raw_gain}"
        );
        assert_eq!(
            rep.get("go"),
            Some(&J::B(false)),
            "teacher-forced multi-slot guard MUST refuse GO even when raw gain is {raw_gain}%"
        );

        // Identifiable Slot-0 exact 1 - TVD is still reported cleanly and separately.
        let s0 = rep.get("slot0_exact").unwrap();
        assert_eq!(s0.get("identifiable"), Some(&J::B(true)));
        assert_eq!(s0.get("slots"), Some(&J::U(40)));
        assert_eq!(s0.get("clears_threshold"), Some(&J::B(true)));
        let s0_gain = s0
            .get("best")
            .unwrap()
            .get("gain_pct")
            .unwrap()
            .num()
            .unwrap();
        assert!(
            s0_gain > M3_GO_PCT,
            "slot-0 gain {s0_gain} should exceed {M3_GO_PCT}%"
        );

        // 2. Single-slot (k=1) trace -> 100% identifiable Slot-0 only -> GO is permitted!
        let specs_k1: Vec<_> = (0..40)
            .map(|_| (1usize, slot_tk.to_vec(), S_HAS_TF_CHECK))
            .collect();
        let t_k1 = mk_trace(0.70, 0.95, 1, 2, &specs_k1);
        let rep_k1 = run(&t_k1, &sel, &[], &[]).expect("m3_sweep present");
        assert_eq!(rep_k1.get("multislot_go_refused"), Some(&J::B(false)));
        assert_eq!(
            rep_k1.get("replay_identifiability").and_then(J::str),
            Some("slot0_only_identifiable")
        );
        assert_eq!(
            rep_k1.get("go"),
            Some(&J::B(true)),
            "single-slot (K=1) identifiable Slot-0 gain >= 5% should allow GO"
        );
    }
}
