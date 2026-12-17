//! Cross-drafter compare: inner join on `(prompt_id, anchor_pos, slot_idx)`, paired
//! prompt-clustered bootstrap, 2x2 disagreement, oracle-union ceiling and the top-k ensemble sweep.

use crate::format::*;
use crate::hw::{self, Hw};
use crate::json_out::J;
use crate::passes::{div, header_json, reached, Rng, HB};

fn key(p: u32, pos: u32, slot: usize) -> u128 {
    ((p as u128) << 64) | ((pos as u128) << 32) | slot as u128
}

/// `(key, round index, slot position)` for every slot of `t`.
fn index(t: &Trace) -> Vec<(u128, u32, u32)> {
    let mut v = Vec::with_capacity(t.slots.len());
    for (i, r) in t.rounds.iter().enumerate() {
        for j in 0..r.k_draft as usize {
            v.push((
                key(r.prompt_id, r.anchor_pos, j),
                i as u32,
                r.slot_offset + j as u32,
            ));
        }
    }
    v
}

/// Did the drafter propose the target at this slot?
fn hit(t: &Trace, pos: u32) -> bool {
    t.slots[pos as usize].draft_tok == t.slots[pos as usize].target_tok
}

fn on_path(t: &Trace, ri: u32, pos: u32) -> Option<usize> {
    let r = t.rounds[ri as usize];
    let j = pos as usize - r.slot_offset as usize;
    reached(t.slots_of(&r), j).then_some(j)
}

fn hband(h: f32) -> usize {
    if !h.is_finite() || h < 0.0 {
        HB - 1
    } else {
        [0.5f32, 1.0, 2.0, 3.0, 4.5]
            .iter()
            .filter(|&&e| h >= e)
            .count()
    }
}

/// Accepted drafts of a chain whose per-depth hit counts are `hits` over `n` reached slots.
fn chain_el(hits: &[u64; MAX_K], n: &[u64; MAX_K]) -> f64 {
    let (mut el, mut surv) = (0.0, 1.0);
    for j in 0..MAX_K {
        if n[j] == 0 {
            break;
        }
        surv *= hits[j] as f64 / n[j] as f64;
        el += surv;
    }
    el
}

/// On `x`'s first rejects: did `y` propose the same target, does `y`'s trace hold it inside its
/// top-128, and is `y`'s shortlist known there. `known` counts a reject without flags only when
/// `y` reports shortlist evidence on some miss of its own. The floor adds one token per round
/// whose first miss `y` could have supplied; what follows that token is not measured.
fn rescue(x: &Trace, y: &Trace, pairs: &[(u32, u32, u32, u32)], el_x: f64, rounds: u64) -> J {
    let signals = (0..y.rounds.len()).any(|i| {
        let r = y.rounds[i];
        y.slots_of(&r)
            .get(usize::from(r.k_accepted))
            .is_some_and(|s| {
                s.draft_rank_of_target > 0 || s.slot_flags & (S_IN_TOP128 | S_IN_U384) != 0
            })
    });
    let (mut n, mut hit, mut top, mut known) = (0u64, 0u64, 0u64, 0u64);
    for &(_, sx, _, sy) in pairs {
        let (a, b) = (x.slots[sx as usize], y.slots[sy as usize]);
        if a.slot_flags & S_FIRST_REJECT == 0 || a.target_tok != b.target_tok {
            continue;
        }
        n += 1;
        // only a slot `y` reached counts as a proposal; deeper slots hang off `y`'s own miss
        let reached_y = b.slot_flags & S_ACCEPTED != 0;
        hit += u64::from(reached_y);
        top += u64::from(
            reached_y
                || b.slot_flags & S_IN_TOP128 != 0
                || (1..=128).contains(&b.draft_rank_of_target),
        );
        known += u64::from(reached_y || signals);
    }
    J::o(vec![
        ("misses", J::U(n)),
        ("other_proposed_target_pct", J::pct(hit, n)),
        ("target_in_other_top128_pct", J::pct(top, n)),
        ("shortlist_known_pct", J::pct(known, n)),
        (
            "el_floor_if_first_miss_rescued",
            J::f(el_x + top as f64 / rounds.max(1) as f64),
        ),
    ])
}

/// Compares `a` (baseline) with `b`. Fails when under half of either trace joins, unless allowed.
pub fn run(a: &Trace, b: &Trace, hw: &Hw, boots: usize, allow_partial: bool) -> Result<J, String> {
    let mut bi = index(b);
    bi.sort_by_key(|x| x.0);
    // (round a, slot a, round b, slot b)
    let pairs: Vec<(u32, u32, u32, u32)> = index(a)
        .iter()
        .filter_map(|(k, ra, sa)| {
            bi.binary_search_by_key(k, |e| e.0)
                .ok()
                .map(|i| (*ra, *sa, bi[i].1, bi[i].2))
        })
        .collect();
    let joined = pairs.len();
    if !allow_partial
        && (joined as f64 * 2.0 < a.slots.len() as f64
            || joined as f64 * 2.0 < b.slots.len() as f64)
    {
        return Err(format!(
            "only {joined} of A's {} slots and of B's {} slots share a (prompt_id, anchor_pos, slot_idx) key; pass --allow-partial to compare anyway",
            a.slots.len(),
            b.slots.len()
        ));
    }
    // Paired rounds join through their slot-0 keys.
    let mut rpairs: Vec<(u32, u32)> = Vec::new();
    for &(ra, sa, rb, sb) in &pairs {
        if sa == a.rounds[ra as usize].slot_offset && sb == b.rounds[rb as usize].slot_offset {
            rpairs.push((ra, rb));
        }
    }
    rpairs.sort_unstable();
    rpairs.dedup();
    let mut pids: Vec<u32> = rpairs
        .iter()
        .map(|&(ra, _)| a.rounds[ra as usize].prompt_id)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    let p = pids.len();
    // Per prompt: rounds, delta E[L], delta k1. `el` and `k1` sum per drafter.
    let (mut per, mut el, mut k1) = (vec![[0f64; 3]; p], [0f64; 2], [0f64; 2]);
    for &(ra, rb) in &rpairs {
        let (x, y) = (a.rounds[ra as usize], b.rounds[rb as usize]);
        let kmin = x.k_draft.min(y.k_draft);
        let (ea, eb) = (
            f64::from(x.k_accepted.min(kmin)),
            f64::from(y.k_accepted.min(kmin)),
        );
        let (ka, kb) = (
            f64::from(hit(a, x.slot_offset)),
            f64::from(hit(b, y.slot_offset)),
        );
        let row = &mut per[pids.binary_search(&x.prompt_id).unwrap_or(0)];
        *row = [row[0] + 1.0, row[1] + ea - eb, row[2] + ka - kb];
        el = [el[0] + ea, el[1] + eb];
        k1 = [k1[0] + ka, k1[1] + kb];
    }
    let n = rpairs.len().max(1) as f64;
    let (mut ci_el, mut ci_k1) = (Vec::with_capacity(boots), Vec::with_capacity(boots));
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..boots {
        let mut s = [0f64; 3];
        for _ in 0..p {
            let row = per[rng.below(p)];
            s[0] += row[0];
            s[1] += row[1];
            s[2] += row[2];
        }
        if s[0] > 0.0 {
            ci_el.push(s[1] / s[0]);
            ci_k1.push(100.0 * s[2] / s[0]);
        }
    }
    let ci = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        let m = v.len();
        if m > 0 {
            J::A(vec![J::f(v[m / 40]), J::f(v[m - 1 - m / 40])])
        } else {
            J::N
        }
    };
    // Both throughputs price the joined rounds, like the paired deltas they sit beside.
    let (ra, rb): (Vec<u32>, Vec<u32>) = rpairs.iter().copied().unzip();
    let (ba, bb) = (hw::base(a, &ra, hw), hw::base(b, &rb, hw));
    // Joined slots that lie on both drafters' accepted paths.
    let both: Vec<(u32, u32, u32, u32, usize)> = pairs
        .iter()
        .filter_map(|&(ra, sa, rb, sb)| Some((ra, sa, rb, sb, on_path(a, ra, sa)?)))
        .filter(|(_, _, rb, sb, _)| on_path(b, *rb, *sb).is_some())
        .collect();
    let depth = |ja: usize| usize::from(ja < MAX_K) * ja;
    let swapped: Vec<(u32, u32, u32, u32)> = pairs
        .iter()
        .map(|&(ra, sa, rb, sb)| (rb, sb, ra, sa))
        .collect();
    // 2x2 disagreement, sliced by A's target class and target entropy
    let (mut cells, mut by_class, mut by_h) = ([0u64; 4], [[0u64; 4]; 8], [[0u64; 4]; HB]);
    for &(_, sa, _, sb, _ja) in &both {
        // cells read [both hit, only A hits, only B hits, neither hits]
        let c = 2 * u64::from(!hit(a, sa)) + u64::from(!hit(b, sb));
        let x = a.slots[sa as usize];
        cells[c as usize] += 1;
        by_class[usize::from(x.tok_class_pair & 15).min(7)][c as usize] += 1;
        by_h[hband(x.entropy_target)][c as usize] += 1;
    }
    // Oracle union: either drafter right per slot, the better one per round.
    let (mut any, mut both_n) = ([0u64; MAX_K], [0u64; MAX_K]);
    for &(_, sa, _, sb, ja) in &both {
        both_n[depth(ja)] += 1;
        any[depth(ja)] += u64::from(hit(a, sa) || hit(b, sb));
    }
    let union_round: f64 = rpairs
        .iter()
        .map(|&(ra, rb)| {
            f64::from(
                a.rounds[ra as usize]
                    .k_accepted
                    .max(b.rounds[rb as usize].k_accepted)
                    .min(
                        a.rounds[ra as usize]
                            .k_draft
                            .min(b.rounds[rb as usize].k_draft),
                    ),
            )
        })
        .sum();
    // Ensemble sweep over the tokens both top-k lists carry.
    let ensemble = if a.topk.is_some() && b.topk.is_some() {
        J::A(
            [0.0, 0.25, 0.5, 0.75, 1.0]
                .into_iter()
                .map(|lam| {
                    let (mut poe, mut gated) = ([0u64; MAX_K], [0u64; MAX_K]);
                    for &(_, sa, _, sb, ja) in &both {
                        let (x, y) = (a.slots[sa as usize], b.slots[sb as usize]);
                        let inv = |h: f32| {
                            if h.is_finite() && h > 0.0 {
                                1.0 / h as f64
                            } else {
                                1.0
                            }
                        };
                        let (wa, wb) = (
                            (1.0 - lam) * inv(x.entropy_draft),
                            lam * inv(y.entropy_draft),
                        );
                        // best score for the plain product of experts and for the entropy-gated one
                        let (mut bp, mut bg) =
                            ((f64::NEG_INFINITY, false), (f64::NEG_INFINITY, false));
                        for p in a.topk_of(sa as usize) {
                            let Some(q) =
                                b.topk_of(sb as usize).iter().find(|q| q.tok_id == p.tok_id)
                            else {
                                continue;
                            };
                            let (la, lb) = (f64::from(p.draft_logp_t1), f64::from(q.draft_logp_t1));
                            let right = p.tok_id == x.target_tok;
                            let (sp, sg) = ((1.0 - lam) * la + lam * lb, wa * la + wb * lb);
                            if sp > bp.0 {
                                bp = (sp, right);
                            }
                            if sg > bg.0 {
                                bg = (sg, right);
                            }
                        }
                        // an empty intersection leaves A's own proposal in place
                        poe[depth(ja)] +=
                            u64::from(if bp.0.is_finite() { bp.1 } else { hit(a, sa) });
                        gated[depth(ja)] +=
                            u64::from(if bg.0.is_finite() { bg.1 } else { hit(a, sa) });
                    }
                    J::o(vec![
                        ("lambda", J::f(lam)),
                        ("poe_k1_pct", J::pct(poe[0], both_n[0])),
                        ("poe_EL", J::f(chain_el(&poe, &both_n))),
                        ("gated_k1_pct", J::pct(gated[0], both_n[0])),
                        ("gated_EL", J::f(chain_el(&gated, &both_n))),
                    ])
                })
                .collect(),
        )
    } else {
        J::N
    };
    Ok(J::o(vec![
        ("schema_version", J::s("dprf-compare-v1")),
        ("hw", J::s(hw.name.clone())),
        (
            "a",
            header_json(
                &a.hdr,
                a.rounds.len() as u64,
                a.slots.len() as u64,
                a.streaming,
                a.truncated_tail_bytes,
            ),
        ),
        (
            "b",
            header_json(
                &b.hdr,
                b.rounds.len() as u64,
                b.slots.len() as u64,
                b.streaming,
                b.truncated_tail_bytes,
            ),
        ),
        (
            "matched",
            J::o(vec![
                ("slots", J::U(joined as u64)),
                ("pct_of_a", J::pct(joined as u64, a.slots.len() as u64)),
                ("pct_of_b", J::pct(joined as u64, b.slots.len() as u64)),
                ("reached_on_both", J::U(both.len() as u64)),
            ]),
        ),
        (
            "paired",
            J::o(vec![
                ("rounds", J::U(rpairs.len() as u64)),
                ("k1_a_pct", J::f(100.0 * k1[0] / n)),
                ("k1_b_pct", J::f(100.0 * k1[1] / n)),
                ("delta_k1_pp", J::f(100.0 * (k1[0] - k1[1]) / n)),
                ("EL_a", J::f(el[0] / n)),
                ("EL_b", J::f(el[1] / n)),
                ("delta_EL", J::f((el[0] - el[1]) / n)),
                ("toks_a", J::f(ba.toks)),
                ("toks_b", J::f(bb.toks)),
                ("delta_toks", J::f(bb.toks - ba.toks)),
                ("ci95_delta_EL", ci(ci_el)),
                ("ci95_delta_k1_pp", ci(ci_k1)),
                ("bootstrap", J::U(boots as u64)),
            ]),
        ),
        (
            "disagreement",
            J::o(vec![
                (
                    "order",
                    J::A(
                        [
                            "A_hit_B_hit",
                            "A_hit_B_miss",
                            "A_miss_B_hit",
                            "A_miss_B_miss",
                        ]
                        .iter()
                        .map(|n| J::s(*n))
                        .collect(),
                    ),
                ),
                ("counts", J::A(cells.iter().map(|c| J::U(*c)).collect())),
                (
                    "by_target_class",
                    J::A(
                        by_class
                            .iter()
                            .map(|r| J::A(r.iter().map(|c| J::U(*c)).collect()))
                            .collect(),
                    ),
                ),
                (
                    "by_entropy_bucket",
                    J::A(
                        by_h.iter()
                            .map(|r| J::A(r.iter().map(|c| J::U(*c)).collect()))
                            .collect(),
                    ),
                ),
            ]),
        ),
        (
            "oracle_union",
            J::o(vec![
                ("round_level_EL", div(union_round, n as u64)),
                ("slot_level_EL", J::f(chain_el(&any, &both_n))),
            ]),
        ),
        (
            "rescue_of_a_misses_by_b",
            rescue(a, b, &pairs, el[0] / n, rpairs.len() as u64),
        ),
        (
            "rescue_of_b_misses_by_a",
            rescue(b, a, &swapped, el[1] / n, rpairs.len() as u64),
        ),
        ("ensemble", ensemble),
    ]))
}
