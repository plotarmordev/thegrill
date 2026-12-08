//! Sampled-decoding coupling: the (tau_d, q_top_p) sweep over TopKRec for Leviathan acceptance and
//! Sun et al. block acceptance, and the exact `1 - TVD` view when only `tvd_exact` is present.

use crate::format::*;
use crate::json_out::J;
use crate::passes::{auc, div, parallel, reached, Rng};

pub const TAUS: [f64; 7] = [0.40, 0.50, 0.55, 0.60, 0.65, 0.70, 0.80];
pub const QS: [f64; 6] = [0.80, 0.85, 0.90, 0.95, 0.99, 1.00];
/// An M3 temperature/nucleus change is a GO only if it lifts block E[L] by this much.
pub const M3_GO_PCT: f64 = 5.0;
/// Monte-Carlo draft chains per round and grid point.
pub const N_MC: usize = 8;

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
        let (mut nt, mut tot) = (0usize, 0.0);
        for i in 0..n {
            toks[i] = tk[i].tok_id;
            // only the first record of a token counts
            if toks[..i].contains(&toks[i]) {
                continue;
            }
            if tk[i].target_logp_t1.is_finite() {
                ord_t[nt] = i as u8;
                // weights stay indexed by record, so sorting `ord_t` cannot detach them
                w[i] = if tt > 0.0 {
                    (tk[i].target_logp_t1 as f64 / tt).exp()
                } else {
                    0.0
                };
                tot += w[i];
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
            for &rec in &ord_t[..=cut] {
                l.p[rec as usize] = w[rec as usize] / norm;
            }
        } else {
            l.p[ord_t[0] as usize] = 1.0;
        }
        sort_desc(&mut l.ord_d[..l.nd], |i| tk[i as usize].draft_logp_t1);
        Some(l)
    }

    /// Draft weights at `tau` in `ord_d` order, cut to the smallest nucleus prefix holding `top_p`.
    fn draft(&self, tk: &[TopKRec], tau: f64, top_p: f64) -> ([f64; MAX_TOPK], usize) {
        let mut w = [0.0; MAX_TOPK];
        let tot: f64 = (0..self.nd)
            .map(|c| {
                w[c] = (tk[self.ord_d[c] as usize].draft_logp_t1 as f64 / tau).exp();
                w[c]
            })
            .sum();
        let mut cut = self.nd.saturating_sub(1);
        let mut cum = 0.0;
        for c in 0..self.nd {
            cum += w[c];
            if cum >= top_p * tot {
                cut = c;
                break;
            }
        }
        (w, cut)
    }

    /// Leviathan acceptance: the overlap sum_v min(P(v), Q(v)) over the stored support.
    pub fn acceptance(&self, tk: &[TopKRec], tau: f64, top_p: f64) -> f64 {
        if self.nd == 0 {
            return 0.0;
        }
        let (w, cut) = self.draft(tk, tau, top_p);
        let norm: f64 = w[..=cut].iter().sum();
        (0..=cut)
            .map(|c| self.p[self.ord_d[c] as usize].min(w[c] / norm))
            .sum()
    }

    /// One token drawn from Q as `(record, Q(token))`.
    fn draw(&self, tk: &[TopKRec], tau: f64, top_p: f64, rng: &mut Rng) -> Option<(usize, f64)> {
        if self.nd == 0 {
            return None;
        }
        let (w, cut) = self.draft(tk, tau, top_p);
        let norm: f64 = w[..=cut].iter().sum();
        let mut x = rng.f64() * norm;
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

/// One sampled draft chain under Sun et al. block verification, as a sum of prefix acceptance
/// probabilities. The prefix through depth j is accepted with probability `min(1, R_j)` where
/// `R_j = p_1..j / q_1..j` is the unclipped path ratio; clipping the product instead of each
/// factor keeps it pointwise at or above Leviathan's per-token acceptance.
#[allow(clippy::too_many_arguments)]
fn chain(
    t: &Trace,
    base: usize,
    own: &[Option<Law>],
    pool: &[Vec<u32>],
    k: usize,
    tau: f64,
    q: f64,
    tt: f64,
    pt: f64,
    rng: &mut Rng,
) -> f64 {
    let (mut cur, mut len) = (1.0, 0.0);
    for j in 0..k {
        let scratch;
        let pos = if j < own.len() {
            base + j
        } else {
            match pool.get(j).filter(|c| !c.is_empty()) {
                Some(c) => c[rng.below(c.len())] as usize,
                None => break,
            }
        };
        let law: &Law = if j < own.len() {
            match &own[j] {
                Some(l) => l,
                None => break,
            }
        } else {
            scratch = Law::new(t.topk_of(pos), tt, pt);
            match &scratch {
                Some(l) => l,
                None => break,
            }
        };
        let Some((i, q_i)) = law.draw(t.topk_of(pos), tau, q, rng) else {
            break;
        };
        cur *= law.p[i] / q_i;
        len += cur.min(1.0);
    }
    len
}

#[allow(clippy::type_complexity)]
fn block_part(
    t: &Trace,
    part: &[u32],
    pool: &[Vec<u32>],
    tt: f64,
    pt: f64,
) -> ([[f64; QS.len()]; TAUS.len()], f64) {
    let (mut sum, mut stock) = ([[0.0; QS.len()]; TAUS.len()], 0.0);
    for &ri in part {
        let r = t.rounds[ri as usize];
        let (k, base) = (r.k_draft as usize, r.slot_offset as usize);
        // Depths past the recorded path draw their law from every slot that reached that depth.
        let own: Vec<Option<Law>> = (0..(r.k_accepted as usize + 1).min(k))
            .map(|j| Law::new(t.topk_of(base + j), tt, pt))
            .collect();
        let mut rng = Rng(0x243F_6A88_85A3_08D3 ^ (ri as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        for _ in 0..N_MC {
            for (ti, &tau) in TAUS.iter().enumerate() {
                for (qi, &q) in QS.iter().enumerate() {
                    sum[ti][qi] += chain(t, base, &own, pool, k, tau, q, tt, pt, &mut rng);
                }
            }
            stock += chain(t, base, &own, pool, k, tt, pt, tt, pt, &mut rng);
        }
    }
    (sum, stock)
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

/// The `m3_sweep` view: null unless the trace is sampled and carries TopKRec.
pub fn run(t: &Trace, sel: &[u32], gum: &[(f32, bool)], negent: &[(f32, bool)]) -> Option<J> {
    let h = t.hdr;
    let (tt, pt) = (h.temp_target as f64, h.top_p_target as f64);
    if !(h.has(F_HAS_TOPK) && h.topk_width > 0 && tt > 0.0) {
        return None;
    }
    // Leviathan acceptance per grid point and depth
    let (mut lev, mut lev_stock, mut cnt) = (
        [[[0.0; MAX_K]; QS.len()]; TAUS.len()],
        [0.0; MAX_K],
        [0u64; MAX_K],
    );
    let mut pool: Vec<Vec<u32>> = vec![Vec::new(); MAX_K];
    for &i in sel {
        let r = t.rounds[i as usize];
        let s = t.slots_of(&r);
        for j in 0..s.len() {
            if !reached(s, j) {
                continue;
            }
            let pos = r.slot_offset as usize + j;
            let Some(law) = Law::new(t.topk_of(pos), tt, pt) else {
                continue;
            };
            for (ti, &tau) in TAUS.iter().enumerate() {
                for (qi, &q) in QS.iter().enumerate() {
                    lev[ti][qi][j] += law.acceptance(t.topk_of(pos), tau, q);
                }
            }
            lev_stock[j] += law.acceptance(t.topk_of(pos), tt, pt);
            cnt[j] += 1;
            pool[j].push(pos as u32);
        }
    }
    let el_of = |a: &[f64; MAX_K]| {
        let (mut el, mut surv) = (0.0, 1.0);
        for j in 0..MAX_K {
            if cnt[j] == 0 {
                break;
            }
            surv *= a[j] / cnt[j] as f64;
            el += surv;
        }
        el
    };
    // Block acceptance per grid point: a fixed number of chains per round, seeded per round so the
    // result does not depend on how the work is sharded.
    let threads = if t.slots.len() >= 32_768 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8)
    } else {
        1
    };
    let draws = sel.len().max(1) as f64 * N_MC as f64;
    let (mut blk, mut blk_stock) = ([[0.0; QS.len()]; TAUS.len()], 0.0);
    for (sum, stock) in parallel(sel.len(), threads, |a, b| {
        block_part(t, &sel[a..b], &pool, tt, pt)
    }) {
        for (x, y) in blk.iter_mut().zip(sum) {
            for (x, y) in x.iter_mut().zip(y) {
                *x += y;
            }
        }
        blk_stock += stock;
    }
    let grid = |f: &dyn Fn(usize, usize) -> f64| {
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
    };
    let pick = |b: (usize, usize, f64), stock: f64| {
        J::o(vec![
            ("taud", J::f(TAUS[b.0])),
            ("qtopp", J::f(QS[b.1])),
            ("EL", J::f(b.2)),
            ("gain_pct", J::f(100.0 * (b.2 / stock - 1.0))),
        ])
    };
    let best_of = |score: &dyn Fn(usize, usize) -> f64| {
        (0..TAUS.len())
            .flat_map(|ti| (0..QS.len()).map(move |qi| (ti, qi, score(ti, qi))))
            .max_by(|a, b| a.2.total_cmp(&b.2))
            .unwrap_or((0, 0, 0.0))
    };
    let (stock_blk, stock_lev) = (blk_stock / draws, el_of(&lev_stock));
    let best = best_of(&|ti, qi| blk[ti][qi] / draws);
    let best_lev = best_of(&|ti, qi| el_of(&lev[ti][qi]));
    Some(J::o(vec![
        ("mode", J::s("topk_sweep")),
        ("tauds", J::A(TAUS.iter().map(|x| J::f(*x)).collect())),
        ("qtopps", J::A(QS.iter().map(|x| J::f(*x)).collect())),
        ("reached_slots", J::U(cnt.iter().sum())),
        ("temp_target", J::f(tt)),
        ("top_p_target", J::f(pt)),
        ("n_mc", J::U(N_MC as u64)),
        ("leviathan_EL", grid(&|ti, qi| el_of(&lev[ti][qi]))),
        ("block_EL", grid(&|ti, qi| blk[ti][qi] / draws)),
        (
            "stock",
            J::o(vec![
                ("leviathan_EL", J::f(stock_lev)),
                ("block_EL", J::f(stock_blk)),
            ]),
        ),
        ("best", pick(best, stock_blk)),
        ("leviathan_best", pick(best_lev, stock_lev)),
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
        ("go", J::B(best.2 >= stock_blk * (1.0 + M3_GO_PCT / 100.0))),
    ]))
}
