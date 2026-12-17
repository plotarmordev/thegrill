//! Suffix-automaton prompt-copy ceiling and the in-prompt shift detector: horizon decay, same-prompt
//! recurrence against a cross-prompt sham, and the prompt intraclass correlation.

use crate::format::*;
use crate::json_out::J;
use crate::passes::{div, reached, Map64, Rng};

/// An M2 per-prompt fast-weights design is a GO only above both of these.
const ICC_GO: f64 = 0.10;
const RATIO_GO: f64 = 1.20;
const NONE: u32 = u32::MAX;
const BANDS: [&str; 5] = ["0_15", "16_47", "48_127", "128_255", "256p"];

/// Rounds sorted by `(prompt_id, anchor_pos)` so every prompt is visited in generation order.
pub fn ordered(t: &Trace, sel: &[u32]) -> Vec<u32> {
    let key = |i: u32| {
        (
            t.rounds[i as usize].prompt_id,
            t.rounds[i as usize].anchor_pos,
        )
    };
    let mut order: Vec<u32> = sel.to_vec();
    order.sort_unstable_by_key(|&i| (key(i), i));
    order
}

/// Suffix automaton. Transitions live in one open-addressed table keyed `(state, token)`, so the
/// build is O(n) for any token alphabet.
pub struct Sam {
    len: Vec<u32>,
    link: Vec<u32>,
    /// Tokens with an outgoing transition, kept per state so a state can be cloned.
    out: Vec<Vec<u32>>,
    next: Map64,
    last: u32,
}

impl Sam {
    pub fn new(tokens: usize) -> Sam {
        Sam {
            len: vec![0],
            link: vec![NONE],
            out: vec![Vec::new()],
            next: Map64::with_capacity(2 * tokens + 16),
            last: 0,
        }
    }

    fn key(st: u32, c: u32) -> u64 {
        ((st as u64) << 32) | c as u64
    }

    fn go(&self, st: u32, c: u32) -> Option<u32> {
        self.next.get(Self::key(st, c))
    }

    fn add(&mut self, st: u32, c: u32, to: u32) {
        self.next.insert(Self::key(st, c), to);
        self.out[st as usize].push(c);
    }

    fn fresh(&mut self, len: u32) -> u32 {
        let id = self.len.len() as u32;
        self.len.push(len);
        self.link.push(NONE);
        self.out.push(Vec::new());
        id
    }

    /// Appends one token.
    pub fn extend(&mut self, c: u32) {
        let cur = self.fresh(self.len[self.last as usize] + 1);
        let mut p = self.last;
        while p != NONE && self.go(p, c).is_none() {
            self.add(p, c, cur);
            p = self.link[p as usize];
        }
        if p == NONE {
            self.link[cur as usize] = 0;
        } else {
            let q = self.go(p, c).expect("transition just found");
            if self.len[p as usize] + 1 == self.len[q as usize] {
                self.link[cur as usize] = q;
            } else {
                let clone = self.fresh(self.len[p as usize] + 1);
                self.link[clone as usize] = self.link[q as usize];
                let outs = self.out[q as usize].clone();
                for c2 in outs {
                    let to = self.go(q, c2).expect("listed transition");
                    self.add(clone, c2, to);
                }
                self.link[q as usize] = clone;
                self.link[cur as usize] = clone;
                while p != NONE && self.go(p, c) == Some(q) {
                    self.next.insert(Self::key(p, c), clone);
                    p = self.link[p as usize];
                }
            }
        }
        self.last = cur;
    }

    /// Longest suffix of the text so far that also occurs earlier in it.
    pub fn repeated_len(&self) -> u32 {
        self.len[self.link[self.last as usize] as usize]
    }

    /// Feeds `c` after the text this automaton was built on. Leaves `st` and `l` at the longest
    /// suffix of the fed text that is a substring of the built text.
    pub fn walk(&self, st: &mut u32, l: &mut u32, c: u32) {
        while *st != 0 && self.go(*st, c).is_none() {
            *st = self.link[*st as usize];
            *l = self.len[*st as usize];
        }
        match self.go(*st, c) {
            Some(n) => {
                *st = n;
                *l += 1;
            }
            None => {
                *st = 0;
                *l = 0;
            }
        }
    }
}

/// Prompt-copy ceiling over the prompts that carry tokens. Returns null when the trace has none.
pub fn copy(t: &Trace, sel: &[u32]) -> J {
    if !t.hdr.has(F_HAS_PROMPT_TOKENS) || t.spans.is_empty() {
        return J::N;
    }
    let order = ordered(t, sel);
    // [source: prompt-only, prompt + generated][rejected 0 / 1][n = 1..=4]
    let mut hit = [[[0u64; 2]; 4]; 2];
    let (mut uniq, mut n_rej, mut slots, mut mismatch, mut prompts) =
        ([0u64; 4], 0u64, 0u64, 0u64, 0u64);
    let mut i = 0;
    while i < order.len() {
        let p = t.rounds[order[i] as usize].prompt_id;
        let start = i;
        while i < order.len() && t.rounds[order[i] as usize].prompt_id == p {
            i += 1;
        }
        let Some(sp) = t.spans.iter().find(|s| s.prompt_id == p) else {
            continue;
        };
        let seq = t.prompt_seq(p).unwrap_or(&[]);
        let pl = sp.prompt_len as usize;
        if pl == 0 || pl >= seq.len() {
            continue;
        }
        prompts += 1;
        let gen = &seq[pl..];
        let mut psam = Sam::new(pl);
        for &c in &seq[..pl] {
            psam.extend(c);
        }
        let mut csam = Sam::new(seq.len());
        for &c in &seq[..pl] {
            csam.extend(c);
        }
        // successor tables for 1- and 2-token contexts: the single next token, or u32::MAX when
        // earlier occurrences disagree
        let mut ctx = [
            Map64::with_capacity(seq.len()),
            Map64::with_capacity(seq.len()),
        ];
        let (mut lp, mut rep, mut uq) = (
            vec![[false; 4]; gen.len()],
            vec![[false; 4]; gen.len()],
            vec![[false; 2]; gen.len()],
        );
        let (mut cur, mut l) = (0u32, 0u32);
        for (gi, &y) in gen.iter().enumerate() {
            psam.walk(&mut cur, &mut l, y);
            for (n, on) in lp[gi].iter_mut().enumerate() {
                *on = l > n as u32;
            }
            for (n, tab) in ctx.iter_mut().enumerate() {
                if pl + gi < n + 1 {
                    continue;
                }
                let mut k = 0u64;
                for &c in &seq[pl + gi - n - 1..pl + gi] {
                    k = k << 32 | c as u64;
                }
                let seen = tab.get(k);
                uq[gi][n] = seen == Some(y);
                tab.insert(
                    k,
                    match seen {
                        None => y,
                        Some(v) if v == y => y,
                        Some(_) => u32::MAX,
                    },
                );
            }
            csam.extend(y);
            let r = csam.repeated_len();
            for (n, on) in rep[gi].iter_mut().enumerate() {
                *on = r > n as u32;
            }
        }
        for &ri in &order[start..i] {
            let r = t.rounds[ri as usize];
            let s = t.slots_of(&r);
            for (j, x) in s.iter().enumerate() {
                if !reached(s, j) {
                    continue;
                }
                let q = target_pos(&r, j);
                if q < pl || q >= seq.len() || seq[q] != x.target_tok {
                    mismatch += 1;
                    continue;
                }
                slots += 1;
                let c = usize::from(x.slot_flags & S_ACCEPTED == 0);
                n_rej += c as u64;
                for n in 0..4 {
                    hit[0][n][c] += u64::from(lp[q - pl][n]);
                    hit[1][n][c] += u64::from(rep[q - pl][n]);
                }
                uniq[c] += u64::from(uq[q - pl][0]);
                uniq[2 + c] += u64::from(uq[q - pl][1]);
            }
        }
    }
    // `match_tokens` counts the target plus the tokens before it: 1 is the bare target, 2 a bigram.
    let table = |src: usize| {
        J::A(
            (1..=4)
                .map(|n| {
                    J::o(vec![
                        ("match_tokens", J::U(n as u64)),
                        (
                            "copy_ceiling_pct",
                            J::pct(hit[src][n - 1][0] + hit[src][n - 1][1], slots),
                        ),
                        ("reject_copyable_pct", J::pct(hit[src][n - 1][1], n_rej)),
                    ])
                })
                .collect(),
        )
    };
    J::o(vec![
        ("prompts", J::U(prompts)), ("tokens", J::U(t.prompt_toks.len() as u64)), ("slots_checked", J::U(slots)),
        ("sequence_mismatches", J::U(mismatch)),
        ("rule", J::s("a slot is copyable at m tokens when the target and the m-1 tokens before it occur earlier in the same source")),
        ("prompt_only", table(0)), ("context", table(1)),
        ("copy_miss_leak_pct", J::o(vec![("unique_n2", J::pct(uniq[1], n_rej)), ("unique_n3", J::pct(uniq[3], n_rej))])),
    ])
}

fn hband(g: u32) -> usize {
    match g {
        0..=15 => 0,
        16..=47 => 1,
        48..=127 => 2,
        128..=255 => 3,
        _ => 4,
    }
}

/// Horizon decay with a prompt-clustered bootstrap, same-prompt recurrence against the
/// cross-prompt sham, and the intraclass correlation of accepted drafts per round.
pub fn shift(t: &Trace, sel: &[u32], boots: usize) -> J {
    let order = ordered(t, sel);
    let mut pids: Vec<u32> = order
        .iter()
        .map(|&i| t.rounds[i as usize].prompt_id)
        .collect();
    pids.dedup();
    let p = pids.len();
    // Per band: rounds, slot-0 accepts, accepted drafts; `pp` holds the same per prompt.
    let (mut band, mut pp, mut icc) = (
        vec![[0u64; 3]; 5],
        vec![[0u64; 3]; 5 * p],
        vec![(0u64, 0f64, 0f64); p],
    );
    for &i in &order {
        let r = t.rounds[i as usize];
        let k1 = u64::from(
            t.slots
                .get(r.slot_offset as usize)
                .is_some_and(|x| x.slot_flags & S_ACCEPTED != 0),
        );
        let ka = r.k_accepted as u64;
        let pi = pids.binary_search(&r.prompt_id).unwrap_or(0);
        let c = &mut icc[pi];
        *c = (c.0 + 1, c.1 + ka as f64, c.2 + (ka * ka) as f64);
        if let Some(b) = gen_pos(&r).map(hband) {
            for row in [&mut band[b], &mut pp[5 * pi + b]] {
                row[0] += 1;
                row[1] += k1;
                row[2] += ka;
            }
        }
    }
    let rate = |c: [u64; 2]| {
        if c[0] > 0 {
            100.0 * c[1] as f64 / c[0] as f64
        } else {
            f64::NAN
        }
    };
    let slope = match (
        band.iter().position(|b| b[0] > 0),
        band.iter().rposition(|b| b[0] > 0),
    ) {
        (Some(a), Some(b)) if a < b => {
            let point = rate([band[b][0], band[b][1]]) - rate([band[a][0], band[a][1]]);
            let mut deltas = Vec::with_capacity(boots);
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            for _ in 0..boots {
                let (mut ea, mut la) = ([0u64; 2], [0u64; 2]);
                for _ in 0..p {
                    let pi = rng.below(p);
                    let (ra, rb) = (&pp[5 * pi + a], &pp[5 * pi + b]);
                    ea[0] += ra[0];
                    ea[1] += ra[1];
                    la[0] += rb[0];
                    la[1] += rb[1];
                }
                if ea[0] > 0 && la[0] > 0 {
                    deltas.push(rate(la) - rate(ea));
                }
            }
            deltas.sort_by(f64::total_cmp);
            let m = deltas.len();
            J::o(vec![
                ("early_band", J::s(BANDS[a])),
                ("late_band", J::s(BANDS[b])),
                ("delta_pp", J::f(point)),
                (
                    "ci95",
                    if m > 0 {
                        J::A(vec![J::f(deltas[m / 40]), J::f(deltas[m - 1 - m / 40])])
                    } else {
                        J::N
                    },
                ),
                ("bootstrap", J::U(boots as u64)),
            ])
        }
        _ => J::N,
    };
    // Token universes per prompt: the whole sequence when carried, else every reached target token.
    let has_seq = t.hdr.has(F_HAS_PROMPT_TOKENS)
        && !t.spans.is_empty()
        && p < 1 << 10
        && pids
            .iter()
            .all(|pid| t.prompt_seq(*pid).is_some_and(|s| s.len() < 1 << 22));
    let mkey = |pi: usize, tok: u32| ((pi as u64) << 32) | tok as u64;
    let mut member = Map64::with_capacity(t.prompt_toks.len() + t.slots.len());
    let mut first = Map64::with_capacity(t.prompt_toks.len());
    // One pass over the prompt-sorted rounds. Sequences feed both tables; without them each
    // prompt's reached target tokens form its universe.
    let mut i = 0;
    while i < order.len() {
        let pid = t.rounds[order[i] as usize].prompt_id;
        let pi = pids.binary_search(&pid).unwrap_or(0);
        match has_seq.then(|| t.prompt_seq(pid)).flatten() {
            Some(seq) => {
                for (pos, &tok) in seq.iter().enumerate() {
                    member.insert(mkey(pi, tok), 1);
                    if first.get(mkey(pi, tok)).is_none() {
                        first.insert(mkey(pi, tok), pos as u32);
                    }
                }
                while i < order.len() && t.rounds[order[i] as usize].prompt_id == pid {
                    i += 1;
                }
            }
            None => {
                while i < order.len() && t.rounds[order[i] as usize].prompt_id == pid {
                    let s = t.slots_of(&t.rounds[order[i] as usize]);
                    for j in 0..s.len() {
                        if reached(s, j) {
                            member.insert(mkey(pi, s[j].target_tok), 1);
                        }
                    }
                    i += 1;
                }
            }
        }
    }
    let (mut n_rej, mut rep, mut sham, mut twice) = (0u64, 0u64, 0u64, 0u64);
    i = 0;
    while i < order.len() {
        let pid = t.rounds[order[i] as usize].prompt_id;
        let pi = pids.binary_search(&pid).unwrap_or(0);
        let (mut seen, mut rejected) = (Map64::with_capacity(64), Map64::with_capacity(64));
        while i < order.len() && t.rounds[order[i] as usize].prompt_id == pid {
            let r = t.rounds[order[i] as usize];
            let s = t.slots_of(&r);
            for (j, x) in s.iter().enumerate() {
                if !reached(s, j) {
                    continue;
                }
                let y = x.target_tok as u64;
                if x.slot_flags & S_ACCEPTED != 0 {
                    if !has_seq {
                        seen.insert(y, 1);
                    }
                    continue;
                }
                n_rej += 1;
                // the same token rejected after an earlier occurrence in the same prompt
                rep += u64::from(if has_seq {
                    first
                        .get(mkey(pi, x.target_tok))
                        .is_some_and(|pos| pos < target_pos(&r, j) as u32)
                } else {
                    seen.get(y).is_some()
                });
                sham += u64::from(member.get(mkey((pi + 1) % p, x.target_tok)).is_some());
                twice += u64::from(rejected.get(y).is_some());
                rejected.insert(y, 1);
                // without sequences every judged target joins the prompt's earlier occurrences
                if !has_seq {
                    seen.insert(y, 1);
                }
            }
            i += 1;
        }
    }
    let (nn, sx): (u64, f64) = icc.iter().fold((0, 0.0), |a, x| (a.0 + x.0, a.1 + x.1));
    let icc_v = if p >= 2 && nn > p as u64 {
        let (n, pr) = (nn as f64, p as f64);
        let mean = sx / n;
        let between: f64 = icc
            .iter()
            .map(|x| x.0 as f64 * (x.1 / x.0 as f64 - mean).powi(2))
            .sum();
        let within: f64 = icc.iter().map(|x| x.2 - x.1 * x.1 / x.0 as f64).sum();
        let (msb, msw) = (between / (pr - 1.0), within / (n - pr));
        let k0 = (n - icc.iter().map(|x| (x.0 * x.0) as f64).sum::<f64>() / n) / (pr - 1.0);
        (msb - msw) / (msb + (k0 - 1.0) * msw)
    } else {
        f64::NAN
    };
    let ratio = if sham > 0 {
        rep as f64 / sham as f64
    } else {
        f64::NAN
    };
    J::o(vec![
        (
            "gen_pos_source",
            J::s(if band.iter().map(|b| b[0]).sum::<u64>() > 0 {
                "anchor_pos - prompt_len"
            } else {
                "unavailable"
            }),
        ),
        ("prompts", J::U(p as u64)),
        (
            "horizon",
            if band.iter().map(|b| b[0]).sum::<u64>() > 0 {
                J::A(
                    band.iter()
                        .enumerate()
                        .filter(|(_, b)| b[0] > 0)
                        .map(|(i, b)| {
                            J::o(vec![
                                ("band", J::s(BANDS[i])),
                                ("rounds", J::U(b[0])),
                                ("k1_pct", J::pct(b[1], b[0])),
                                ("EL", div(b[2] as f64, b[0])),
                            ])
                        })
                        .collect(),
                )
            } else {
                J::N
            },
        ),
        ("slope_k1_early_to_late_pp", slope),
        (
            "recurrence",
            J::o(vec![
                ("rejects", J::U(n_rej)),
                ("r_repeat_pct", J::pct(rep, n_rej)),
                ("r_sham_pct", J::pct(sham, n_rej)),
                ("ratio", J::f(ratio)),
                ("repeated_mistake_pct", J::pct(twice, n_rej)),
            ]),
        ),
        ("icc", J::f(icc_v)),
        (
            "go_rule",
            J::s(format!("icc >= {ICC_GO} and repeat/sham >= {RATIO_GO}")),
        ),
        ("go", J::B(icc_v >= ICC_GO && ratio >= RATIO_GO)),
    ])
}
