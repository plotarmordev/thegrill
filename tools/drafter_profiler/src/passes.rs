//! One pass over the selected rounds feeds every count-only view: per-depth survival, rank
//! waterfall, entropy buckets, class confusion, value-weighted rejection buckets and cascade
//! counts. Accumulators are fixed arrays, so the scan allocates nothing per slot.

use crate::format::*;
use crate::hw::{self, Base, Extra, Hw};
use crate::json_out::J;
use crate::{sam_shift, sweep_m3};
use std::borrow::Cow;

pub const RANK_KS: [u32; 10] = [1, 2, 3, 4, 8, 16, 32, 64, 128, 384];
pub const REJ_BUCKETS: [&str; 9] = [
    "rank2",
    "rank3_4",
    "rank5_8",
    "rank9_16",
    "rank17_64",
    "rank65_384",
    "rank2_128_unknown",
    "rank129_384_unknown",
    "gt_u384_or_oov",
];
pub const TRANK_BUCKETS: [&str; 7] = ["1", "2", "3", "4_8", "9_32", "gt32", "unknown"];
pub const H_LABELS: [&str; 6] = [
    "[0,0.5)",
    "[0.5,1)",
    "[1,2)",
    "[2,3)",
    "[3,4.5)",
    "[4.5,inf)",
];
pub const CLASS_NAMES: [&str; 8] = [
    "Unknown",
    "WordStart",
    "Subword",
    "Punct",
    "Whitespace",
    "Numeric",
    "Code",
    "Special",
];
pub const CLASS_SHORT: [&str; 8] = ["?", "Wd", "Sw", "Pu", "WS", "Nm", "Cd", "Sp"];
/// A MidVerify-Shed design is a GO only if it clears this gain.
pub const M7_GO_PCT: f64 = 10.0;
/// Entropy buckets: 6 measured, then 1 unknown.
pub const HB: usize = 7;
/// VW-RF entropy level: 7 target buckets, then 7 drafter-proxy buckets.
const VWF: usize = 2 * HB;
const RH: usize = RANK_KS.len() + 1;

/// Generation-position band selected with `--band`.
#[derive(Clone, Copy, PartialEq)]
pub enum Band {
    All,
    Body,
    Prefix,
    Tail,
}

impl Band {
    pub fn parse(s: &str) -> Result<Band, String> {
        match s {
            "all" => Ok(Band::All),
            "body_48_255" => Ok(Band::Body),
            "prefix_0_47" => Ok(Band::Prefix),
            "tail_256p" => Ok(Band::Tail),
            _ => Err(format!(
                "unknown band {s:?}: expected all, body_48_255, prefix_0_47 or tail_256p"
            )),
        }
    }
}

/// Rounds of `t` inside `band`, in file order. `all` keeps every round whatever its prompt_len.
pub fn select(t: &Trace, band: Band) -> Result<Vec<u32>, String> {
    let in_band = |r: &RoundRec| {
        gen_pos(r).is_some_and(|g| match band {
            Band::All => true,
            Band::Body => (48..256).contains(&g),
            Band::Prefix => g < 48,
            Band::Tail => g >= 256,
        })
    };
    let sel: Vec<u32> = (0..t.rounds.len() as u32)
        .filter(|&i| band == Band::All || in_band(&t.rounds[i as usize]))
        .collect();
    if sel.is_empty() {
        return Err(match band {
            Band::All => "trace has no rounds".to_string(),
            _ => format!("no round falls in this band (it needs prompt_len > 0 on every round); {} rounds in trace", t.rounds.len()),
        });
    }
    Ok(sel)
}

/// SplitMix64: the one deterministic generator behind every bootstrap and Monte-Carlo draw.
pub struct Rng(pub u64);

impl Rng {
    pub fn word(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn f64(&mut self) -> f64 {
        (self.word() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform integer below `n` (which must be nonzero).
    pub fn below(&mut self, n: usize) -> usize {
        (self.f64() * n as f64) as usize
    }
}

/// Open-addressed `u64 -> u32` table with linear probing; `u64::MAX` marks an empty slot.
pub struct Map64 {
    keys: Vec<u64>,
    vals: Vec<u32>,
    mask: u64,
    live: usize,
}

impl Map64 {
    pub fn with_capacity(n: usize) -> Map64 {
        let cap = (2 * n + 16).next_power_of_two();
        Map64 {
            keys: vec![u64::MAX; cap],
            vals: vec![0; cap],
            mask: cap as u64 - 1,
            live: 0,
        }
    }

    fn slot(&self, key: u64) -> usize {
        let mut h = key.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^= h >> 29;
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        ((h ^ (h >> 32)) & self.mask) as usize
    }

    pub fn get(&self, key: u64) -> Option<u32> {
        let mut i = self.slot(key);
        loop {
            if self.keys[i] == key {
                return Some(self.vals[i]);
            }
            if self.keys[i] == u64::MAX {
                return None;
            }
            i = (i + 1) & self.mask as usize;
        }
    }

    pub fn insert(&mut self, key: u64, val: u32) {
        if (self.live + 1) * 2 > self.keys.len() {
            let old = std::mem::replace(self, Map64::with_capacity(self.keys.len()));
            for (k, v) in old.keys.into_iter().zip(old.vals) {
                if k != u64::MAX {
                    self.insert(k, v);
                }
            }
        }
        let mut i = self.slot(key);
        while self.keys[i] != u64::MAX && self.keys[i] != key {
            i = (i + 1) & self.mask as usize;
        }
        self.live += (self.keys[i] == u64::MAX) as usize;
        self.keys[i] = key;
        self.vals[i] = val;
    }
}

pub fn parallel<T: Send>(
    n: usize,
    threads: usize,
    f: impl Fn(usize, usize) -> T + Sync + Send,
) -> Vec<T> {
    if threads <= 1 || n == 0 {
        return vec![f(0, n)];
    }
    let threads = threads.min(n);
    let shard = n.div_ceil(threads);
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|k| {
                let (a, b) = ((k * shard).min(n), ((k + 1) * shard).min(n));
                s.spawn(move || f(a, b))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("scan thread panicked"))
            .collect()
    })
}

/// Per-depth survival. `acc[j]` is the chance a round accepts slot `j`, `alpha[j]` the chance it
/// accepts once reached, `tail[j]` the unconditional accepted tail, and `w[j]` the value of
/// repairing a first reject, including the tail conditional on accepting that slot.
#[derive(Clone)]
pub struct Surv {
    pub depth: [f64; MAX_K],
    pub acc: [f64; MAX_K],
    pub alpha: [f64; MAX_K],
    pub tail: [f64; MAX_K],
    pub w: [f64; MAX_K],
    pub el: f64,
    pub n: u64,
}

#[derive(Clone)]
pub struct Acc {
    pub rounds: u64,
    pub k_acc: u64,
    pub k_draft: u64,
    pub k_min: u16,
    pub k_max: u16,
    pub full: u64,
    pub depth: [u64; MAX_K],
    pub acc: [u64; MAX_K],
    pub after: [u64; MAX_K],
    pub rec_n: u64,
    pub rec_ok: u64,
    pub tf: u64,
    /// `pi[j][c]`: reached slots at depth `j` whose target sits at draft rank `c` (1..=16); index 17
    /// holds ranks known to lie beyond 16.
    pub pi: [[u64; 18]; MAX_K],
    /// Reached rejects per depth whose target rank is only known to be at or beyond `rank_floor + 1`,
    /// then those with neither a rank nor a shortlist flag.
    pub beyond: [u64; MAX_K],
    pub flagless: [u64; MAX_K],
    pub rank_floor: u32,
    /// Target rank at most `RANK_KS[i]` over reached slots: all, slot 0, body band; then the totals.
    pub rank: [[u64; RH]; 3],
    pub rej_rank: [u64; 9],
    pub trank: [u64; 7],
    /// Shortlist knowledge over reached slots: any, inside top-128, inside U384, then first rejects carrying any.
    pub short: [u64; 4],
    /// Per entropy source (target, draft) and bucket: reached, first rejects, accepted.
    pub h_n: [[u64; HB]; 2],
    pub h_rej: [[u64; HB]; 2],
    pub h_acc: [[u64; HB]; 2],
    pub h_p: [[f64; HB]; 2],
    pub h_pn: [[u64; HB]; 2],
    pub h_tvd: [[f64; HB]; 2],
    pub h_tvdn: [[u64; HB]; 2],
    /// Target class (row) against draft class (column) over reached slots.
    pub cls: [[u64; 8]; 8],
    /// Reached slots with a finite entropy_target, p_target_tok, tvd_exact, token class.
    pub cov: [u64; 4],
    /// First rejects by `(depth, entropy level, class pair)`.
    pub vwr: Vec<u64>,
    /// `(score, is_reject)` over reached slots for the MidVerify probe, the Gumbel margin and
    /// minus the drafter entropy.
    pub mid: Vec<(f32, bool)>,
    pub gum: Vec<(f32, bool)>,
    pub negent: Vec<(f32, bool)>,
}

impl Acc {
    fn new() -> Acc {
        Acc {
            rounds: 0,
            k_acc: 0,
            k_draft: 0,
            k_min: u16::MAX,
            k_max: 0,
            full: 0,
            depth: [0; MAX_K],
            acc: [0; MAX_K],
            after: [0; MAX_K],
            rec_n: 0,
            rec_ok: 0,
            tf: 0,
            pi: [[0; 18]; MAX_K],
            beyond: [0; MAX_K],
            flagless: [0; MAX_K],
            rank_floor: u32::MAX,
            rank: [[0; RH]; 3],
            rej_rank: [0; 9],
            trank: [0; 7],
            short: [0; 4],
            h_n: [[0; HB]; 2],
            h_rej: [[0; HB]; 2],
            h_acc: [[0; HB]; 2],
            h_p: [[0.0; HB]; 2],
            h_pn: [[0; HB]; 2],
            h_tvd: [[0.0; HB]; 2],
            h_tvdn: [[0; HB]; 2],
            cls: [[0; 8]; 8],
            cov: [0; 4],
            vwr: vec![0; MAX_K * VWF * 64],
            mid: Vec::new(),
            gum: Vec::new(),
            negent: Vec::new(),
        }
    }

    fn partial(&mut self, j: usize, floor: u32) {
        self.beyond[j] += 1;
        self.rank_floor = self.rank_floor.min(floor);
    }

    fn merge(&mut self, o: Acc) {
        macro_rules! add {
            ($a:expr, $b:expr) => {
                for (x, y) in $a.iter_mut().zip($b) {
                    *x += y;
                }
            };
        }
        add!(self.depth, o.depth);
        add!(self.acc, o.acc);
        add!(self.after, o.after);
        add!(self.rej_rank, o.rej_rank);
        add!(self.trank, o.trank);
        add!(self.short, o.short);
        add!(self.beyond, o.beyond);
        add!(self.flagless, o.flagless);
        self.rank_floor = self.rank_floor.min(o.rank_floor);
        add!(self.cov, o.cov);
        add!(self.vwr, o.vwr);
        self.rounds += o.rounds;
        self.k_acc += o.k_acc;
        self.k_draft += o.k_draft;
        self.k_min = self.k_min.min(o.k_min);
        self.k_max = self.k_max.max(o.k_max);
        self.full += o.full;
        self.rec_n += o.rec_n;
        self.rec_ok += o.rec_ok;
        self.tf += o.tf;
        for (r1, r2) in self.pi.iter_mut().zip(o.pi) {
            add!(r1, r2);
        }
        for (r1, r2) in self.rank.iter_mut().zip(o.rank) {
            add!(r1, r2);
        }
        for (r1, r2) in self.cls.iter_mut().zip(o.cls) {
            add!(r1, r2);
        }
        for (r1, r2) in self
            .h_n
            .iter_mut()
            .zip(o.h_n)
            .chain(self.h_rej.iter_mut().zip(o.h_rej))
            .chain(self.h_acc.iter_mut().zip(o.h_acc))
            .chain(self.h_pn.iter_mut().zip(o.h_pn))
            .chain(self.h_tvdn.iter_mut().zip(o.h_tvdn))
        {
            add!(r1, r2);
        }
        for (r1, r2) in self
            .h_p
            .iter_mut()
            .zip(o.h_p)
            .chain(self.h_tvd.iter_mut().zip(o.h_tvd))
        {
            add!(r1, r2);
        }
        self.mid.extend(o.mid);
        self.gum.extend(o.gum);
        self.negent.extend(o.negent);
    }
}

fn hb(h: f32) -> usize {
    [0.5f32, 1.0, 2.0, 3.0, 4.5]
        .iter()
        .filter(|&&e| h >= e)
        .count()
}

fn nib(n: u8) -> usize {
    (n & 15).min(7) as usize
}

fn rank_le(rank: u32, flags: u8, k: u32) -> bool {
    if rank > 0 {
        rank <= k
    } else if flags & S_IN_TOP128 != 0 {
        128 <= k
    } else {
        flags & S_IN_U384 != 0 && 384 <= k
    }
}

fn rej_bucket(rank: u32, flags: u8) -> usize {
    match rank {
        2 => 0,
        3..=4 => 1,
        5..=8 => 2,
        9..=16 => 3,
        17..=64 => 4,
        65..=384 => 5,
        _ if flags & S_IN_TOP128 != 0 => 6,
        _ if flags & S_IN_U384 != 0 => 7,
        _ => 8,
    }
}

fn trank_bucket(rank: u32) -> usize {
    match rank {
        0 => 6,
        1 => 0,
        2 => 1,
        3 => 2,
        4..=8 => 3,
        9..=32 => 4,
        _ => 5,
    }
}

/// Is slot `j` on a path of accepted drafts? Only then is its target token a real miss; slots after
/// a rejection were drafted from a wrong prefix.
pub fn reached(s: &[SlotRec], j: usize) -> bool {
    let x = &s[j];
    x.parent_slot < 0 || s[x.parent_slot as usize].slot_flags & S_ACCEPTED != 0
}

fn scan_part(t: &Trace, part: &[u32]) -> Acc {
    let mut a = Acc::new();
    for &ri in part {
        let r = t.rounds[ri as usize];
        let (k, ka) = (r.k_draft as usize, r.k_accepted as usize);
        a.rounds += 1;
        a.k_acc += ka as u64;
        a.k_draft += k as u64;
        a.k_min = a.k_min.min(r.k_draft);
        a.k_max = a.k_max.max(r.k_draft);
        a.full += u64::from(k > 0 && ka == k);
        let body = gen_pos(&r).is_some_and(|g| (48..256).contains(&g));
        let s = t.slots_of(&r);
        let width = usize::from(t.hdr.has(F_HAS_TOPK)) * usize::from(t.hdr.topk_width);
        for (j, x) in s.iter().enumerate() {
            if !reached(s, j) {
                a.after[j] += 1;
                a.rec_n += 1;
                a.rec_ok += u64::from(x.slot_flags & S_RECYCLABLE != 0);
                a.tf += u64::from(x.slot_flags & S_HAS_TF_CHECK != 0);
                continue;
            }
            let (acc, f, rank) = (
                x.slot_flags & S_ACCEPTED != 0,
                x.slot_flags,
                x.draft_rank_of_target,
            );
            a.depth[j] += 1;
            a.acc[j] += u64::from(acc);
            match rank {
                1..=16 => a.pi[j][rank as usize] += 1,
                _ if acc => a.pi[j][1] += 1,
                17.. => a.pi[j][17] += 1,
                _ if width >= 16 => a.pi[j][17] += 1,
                _ if width > 0 => a.partial(j, width as u32),
                _ if f & S_IN_U384 != 0 && f & S_IN_TOP128 == 0 => a.pi[j][17] += 1,
                _ if f & S_IN_TOP128 != 0 => a.partial(j, 1),
                _ => a.flagless[j] += 1,
            }
            a.short[0] +=
                u64::from(acc || (1..=384).contains(&rank) || f & (S_IN_TOP128 | S_IN_U384) != 0);
            a.short[1] += u64::from(acc || (1..=128).contains(&rank) || f & S_IN_TOP128 != 0);
            a.short[2] += u64::from(acc || (1..=384).contains(&rank) || f & S_IN_U384 != 0);
            a.short[3] += u64::from(!acc && (rank > 0 || f & (S_IN_TOP128 | S_IN_U384) != 0));
            for (bi, on) in [true, j == 0, body].into_iter().enumerate() {
                if on {
                    a.rank[bi][RANK_KS.len()] += 1;
                    for (i, &kk) in RANK_KS.iter().enumerate() {
                        a.rank[bi][i] += u64::from(rank_le(rank, f, kk));
                    }
                }
            }
            if !acc {
                a.rej_rank[rej_bucket(rank, f)] += 1;
                let h = if x.entropy_target.is_finite() && x.entropy_target >= 0.0 {
                    hb(x.entropy_target)
                } else if x.entropy_draft.is_finite() && x.entropy_draft >= 0.0 {
                    HB + hb(x.entropy_draft)
                } else {
                    6
                };
                a.vwr[(j * VWF + h) * 64
                    + nib(x.tok_class_pair) * 8
                    + nib(x.tok_class_pair >> 4)] += 1;
            }
            a.trank[trank_bucket(x.target_rank_of_draft)] += 1;
            for (fi, e) in [x.entropy_target, x.entropy_draft].into_iter().enumerate() {
                if e.is_finite() && e >= 0.0 {
                    let b = hb(e);
                    a.h_n[fi][b] += 1;
                    a.h_rej[fi][b] += u64::from(!acc);
                    a.h_acc[fi][b] += u64::from(acc);
                    if x.p_target_tok.is_finite() {
                        a.h_p[fi][b] += x.p_target_tok as f64;
                        a.h_pn[fi][b] += 1;
                    }
                    if x.tvd_exact.is_finite() {
                        a.h_tvd[fi][b] += 1.0 - x.tvd_exact as f64;
                        a.h_tvdn[fi][b] += 1;
                    }
                }
            }
            a.cov[0] += u64::from(x.entropy_target.is_finite());
            a.cov[1] += u64::from(x.p_target_tok.is_finite());
            a.cov[2] += u64::from(x.tvd_exact.is_finite());
            a.cov[3] += u64::from(x.tok_class_pair != 0);
            if x.tok_class_pair != 0 {
                a.cls[nib(x.tok_class_pair)][nib(x.tok_class_pair >> 4)] += 1;
            }
            if x.mid_reject_logit.is_finite() {
                a.mid.push((x.mid_reject_logit, !acc));
            }
            if x.gumbel_margin.is_finite() {
                a.gum.push((x.gumbel_margin, !acc));
            }
            if x.entropy_draft.is_finite() {
                a.negent.push((-x.entropy_draft, !acc));
            }
        }
    }
    a
}

/// Single-threaded below 32,768 slots; otherwise up to 8 shards split on round boundaries, each
/// writing only its own accumulator.
pub fn scan(t: &Trace, sel: &[u32]) -> Acc {
    let threads = if t.slots.len() >= 32_768 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8)
    } else {
        1
    };
    let mut acc = Acc::new();
    for part in parallel(sel.len(), threads, |a, b| scan_part(t, &sel[a..b])) {
        acc.merge(part);
    }
    acc
}

pub fn survival(a: &Acc) -> Surv {
    let n = a.rounds.max(1) as f64;
    let mut s = Surv {
        depth: [0.0; MAX_K],
        acc: [0.0; MAX_K],
        alpha: [0.0; MAX_K],
        tail: [0.0; MAX_K],
        w: [0.0; MAX_K],
        el: a.k_acc as f64 / n,
        n: a.rounds,
    };
    for j in 0..MAX_K {
        s.depth[j] = a.depth[j] as f64 / n;
        s.acc[j] = a.acc[j] as f64 / n;
        s.alpha[j] = if a.depth[j] > 0 {
            a.acc[j] as f64 / a.depth[j] as f64
        } else {
            f64::NAN
        };
    }
    let mut tail = 0.0;
    for j in (0..MAX_K).rev() {
        s.tail[j] = tail;
        // First-reject counts already include the probability of reaching j.
        s.w[j] = if s.acc[j] > 0.0 {
            1.0 + tail / s.acc[j]
        } else {
            1.0
        };
        tail += s.acc[j];
    }
    s
}

/// Mann-Whitney ROC-AUC of `score` for the `true` labels. Mid-ranks handle ties; above 50,000
/// scores a 1,024-bin histogram keeps it linear. `None` when one class is empty.
pub fn auc(scores: &[(f32, bool)]) -> Option<f64> {
    let (mut pos, mut neg) = (0u64, 0u64);
    let mut s: Vec<(f32, u8)> = scores
        .iter()
        .filter(|x| x.0.is_finite())
        .map(|&(v, l)| {
            pos += u64::from(l);
            neg += u64::from(!l);
            (v, u8::from(l))
        })
        .collect();
    if pos == 0 || neg == 0 {
        return None;
    }
    let denom = pos as f64 * neg as f64;
    if s.len() > 50_000 {
        let (lo, hi) = s.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |a, x| {
            (a.0.min(x.0), a.1.max(x.0))
        });
        let mut hist = [(0u64, 0u64); 1024];
        for &(v, l) in &s {
            let b = ((v - lo) as f64 / (hi - lo) as f64 * 1023.0) as usize;
            if l == 1 {
                hist[b].0 += 1
            } else {
                hist[b].1 += 1
            }
        }
        let (mut below, mut a) = (0.0, 0.0);
        for &(p, n) in &hist {
            a += p as f64 * (below + n as f64 / 2.0);
            below += n as f64;
        }
        return Some(a / denom);
    }
    s.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let (mut rank_sum, mut i) = (0.0f64, 0usize);
    while i < s.len() {
        let mut j = i + 1;
        while j < s.len() && s[j].0 == s[i].0 {
            j += 1;
        }
        rank_sum += (i..j).filter(|&k| s[k].1 == 1).count() as f64 * (i + j + 1) as f64 / 2.0;
        i = j;
    }
    Some((rank_sum - pos as f64 * (pos as f64 + 1.0) / 2.0) / denom)
}

pub fn div(sum: f64, n: u64) -> J {
    if n > 0 {
        J::f(sum / n as f64)
    } else {
        J::N
    }
}

fn opt(on: bool, f: impl FnOnce() -> J) -> J {
    if on {
        f()
    } else {
        J::N
    }
}

fn num_of(j: &J, key: &str) -> f64 {
    j.get(key).and_then(J::num).unwrap_or(f64::NAN)
}

/// Geometric chain trace for self-tests: each slot on the accepted path is accepted with chance `p`.
pub fn geometric(p: f64, k: usize, n: usize) -> Trace<'static> {
    let mut rng = Rng(0x1234_5678_9ABC_DEF0);
    let (mut rounds, mut slots) = (Vec::with_capacity(n), Vec::with_capacity(n * k));
    let unknown = SlotRec {
        p_target_tok: f32::NAN,
        p_draft_tok: f32::NAN,
        q_draft_tok: f32::NAN,
        q_target_tok: f32::NAN,
        entropy_target: f32::NAN,
        entropy_draft: f32::NAN,
        tvd_exact: f32::NAN,
        mid_reject_logit: f32::NAN,
        gumbel_margin: f32::NAN,
        ..SlotRec::default()
    };
    for i in 0..n {
        let mut ka = 0usize;
        for j in 0..k {
            let on_path = j == ka;
            let accepted = on_path && rng.f64() < p;
            ka += usize::from(accepted);
            slots.push(SlotRec {
                round_idx: i as u32,
                draft_tok: u32::from(!accepted),
                draft_rank_of_target: if accepted { 1 } else { u32::from(on_path) * 7 },
                slot_idx: j as u16,
                parent_slot: j as i16 - 1,
                slot_flags: (S_ACCEPTED * u8::from(accepted))
                    | (S_FIRST_REJECT * u8::from(on_path && !accepted))
                    | (S_AFTER_REJECT * u8::from(!on_path)),
                ..unknown
            });
        }
        rounds.push(RoundRec {
            prompt_id: (i % 32) as u32,
            anchor_pos: 100 + (i * k) as u32,
            slot_offset: (i * k) as u32,
            k_draft: k as u16,
            k_accepted: ka as u16,
            prompt_len: 100,
            ..RoundRec::default()
        });
    }
    let mut model_id = [0u8; 32];
    model_id[..7].copy_from_slice(b"synth-k");
    Trace {
        hdr: Header {
            magic: *b"DPRF",
            version: VERSION,
            endian_bom: BOM,
            header_bytes: HEADER_BYTES as u32,
            vocab_size: 8,
            n_prompts: 32,
            hw_profile_id: 1,
            max_k: k as u16,
            n_rounds: n as u64,
            n_slots: (n * k) as u64,
            model_id,
            ..Header::default()
        },
        rounds: Cow::Owned(rounds),
        slots: Cow::Owned(slots),
        topk: None,
        spans: Cow::Owned(Vec::new()),
        prompt_toks: Cow::Owned(Vec::new()),
        custom_v: None,
        truncated_tail_bytes: 0,
        streaming: false,
    }
}

/// `pi[d][c]`: share of the reached slots at depth `d` whose target sits at draft rank `c`
/// (1..=16). A rank known only as at or beyond `floor + 1` lands on `floor + 1`, so the result is
/// an upper bound whenever such slots exist; `floor = 16` leaves them out instead.
pub fn rank_pi(a: &Acc, floor: usize) -> [[f64; 17]; MAX_K] {
    let mut pi = [[0.0; 17]; MAX_K];
    for d in 0..MAX_K {
        let n = a.depth[d].max(1) as f64;
        for c in 1..=16 {
            pi[d][c] = a.pi[d][c] as f64 / n;
        }
        if floor < 16 {
            pi[d][floor + 1] += a.beyond[d] as f64 / n;
        }
    }
    pi
}

/// The lower bound omits ranks known only to exceed `rank_floor`; the upper puts them just above it.
fn tree_bounds(a: &Acc) -> hw::TreeBounds {
    // Deeper slots on adaptive traces are selected for easy prefixes, not missing at random.
    if a.k_min == 0 || a.k_min != a.k_max {
        return Err("invalid_dynamic_k");
    }
    if a.flagless.iter().sum::<u64>() > 0 && a.short[3] == 0 {
        return Err("missing_ranks");
    }
    let depth = a.depth.iter().rposition(|d| *d > 0).map_or(0, |j| j + 1);
    let lower = hw::opt_tree(&rank_pi(a, 16), depth);
    let upper = if a.beyond.iter().any(|&n| n > 0) {
        hw::opt_tree(&rank_pi(a, a.rank_floor as usize), depth).el
    } else {
        lower.el
    };
    Ok((lower, upper))
}

fn opt_tree_view(a: &Acc, b: &Base, hw: &Hw, tree: &hw::TreeBounds) -> J {
    let chain = b.el;
    let (opt, upper) = match tree {
        Ok(bounds) => bounds,
        Err(status) => {
            let note = if *status == "invalid_dynamic_k" {
                "Tree pricing requires a fixed positive draft length.".to_string()
            } else {
                let unknown: u64 = a.flagless.iter().sum();
                format!("{unknown} rejects carry neither a rank nor a shortlist status, so no tree gain can be priced")
            };
            return J::o(vec![
                ("chain_EL", J::f(chain)),
                ("status", J::s(*status)),
                ("note", J::s(note)),
            ]);
        }
    };
    let lower = &opt.el;
    let array = |el: &[f64; 16]| J::A(el.iter().map(|x| J::f(*x)).collect());
    let known16: u64 = a.pi.iter().map(|r| r[1..=16].iter().sum::<u64>()).sum();
    J::o(vec![
        (
            "rank_known_to_16_pct",
            J::pct(known16, a.depth.iter().sum()),
        ),
        ("rank_bounded_slots", J::U(a.beyond.iter().sum())),
        ("chain_EL", J::f(chain)),
        (
            "EL_by_budget",
            if lower == upper { array(lower) } else { J::N },
        ),
        (
            "EL_lower_by_budget",
            if lower == upper { J::N } else { array(lower) },
        ),
        (
            "EL_upper_by_budget",
            if lower == upper { J::N } else { array(upper) },
        ),
        (
            "status",
            J::s(if lower == upper {
                opt.status(lower.len() - 1, upper)
            } else {
                "lower_bound"
            }),
        ),
        (
            "rows",
            J::A(
                lower
                    .iter()
                    .enumerate()
                    .filter(|(_, x)| **x > 0.0)
                    .map(|(i, x)| {
                        let toks = b.price(*x, hw.v(i as f64 + 2.0), b.draft_ms);
                        J::o(vec![
                            ("nodes", J::U(i as u64 + 1)),
                            ("status", J::s(opt.status(i, upper))),
                            ("is_chain", J::B(opt.max_fanout[i] == 1)),
                            ("max_fanout", J::U(opt.max_fanout[i] as u64)),
                            ("EL", J::f(*x)),
                            ("toks_dec", J::f(toks)),
                            ("gain_pct", J::f(100.0 * (toks / b.toks - 1.0))),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn rank_view(a: &Acc, reached: u64) -> J {
    let n_rej: u64 = a.rej_rank.iter().sum();
    let counts = |names: &[&str], v: &[u64], total: u64| -> J {
        J::A(
            names
                .iter()
                .zip(v)
                .map(|(name, n)| {
                    J::o(vec![
                        ("bucket", J::s(*name)),
                        ("n", J::U(*n)),
                        ("pct", J::pct(*n, total)),
                    ])
                })
                .collect(),
        )
    };
    J::o(vec![
        ("shortlist_coverage_pct", J::pct(a.short[0], reached)),
        ("in_top128_pct", J::pct(a.short[1], reached)),
        ("in_u384_pct", J::pct(a.short[2], reached)),
        // a reject without flags is beyond U384 only if the writer reports shortlist evidence on misses
        (
            "gt_u384_pct",
            if a.short[3] > 0 {
                J::pct(reached.saturating_sub(a.short[2]), reached)
            } else {
                J::N
            },
        ),
        (
            "rejects_with_shortlist_signal_pct",
            J::pct(a.short[3], n_rej),
        ),
        ("recall_is_lower_bound", J::B(n_rej > 0 && a.short[3] == 0)),
        (
            "recall_at_k",
            J::A(
                RANK_KS
                    .iter()
                    .enumerate()
                    .map(|(i, &k)| {
                        J::o(vec![
                            ("k", J::U(k as u64)),
                            ("all_pct", J::pct(a.rank[0][i], a.rank[0][RANK_KS.len()])),
                            ("slot0_pct", J::pct(a.rank[1][i], a.rank[1][RANK_KS.len()])),
                            (
                                "body_48_255_pct",
                                J::pct(a.rank[2][i], a.rank[2][RANK_KS.len()]),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("rejections", counts(&REJ_BUCKETS, &a.rej_rank, n_rej)),
        (
            "target_rank_of_draft",
            opt(a.trank[6] < reached, || {
                counts(&TRANK_BUCKETS, &a.trank, reached)
            }),
        ),
    ])
}

fn entropy_view(a: &Acc, reached: u64) -> J {
    let table = |f: usize| -> J {
        let known: u64 = a.h_n[f][..6].iter().sum();
        let rej: u64 = a.h_rej[f][..6].iter().sum();
        J::o(vec![
            ("slots", J::U(known)),
            ("rejects", J::U(rej)),
            (
                "reducible_rejection_index_pct",
                J::pct(a.h_rej[f][0] + a.h_rej[f][1] + a.h_rej[f][2], rej),
            ),
            (
                "rows",
                J::A(
                    (0..6)
                        .map(|b| {
                            J::o(vec![
                                ("bucket", J::s(H_LABELS[b])),
                                ("slot_share_pct", J::pct(a.h_n[f][b], known)),
                                ("reject_share_pct", J::pct(a.h_rej[f][b], rej)),
                                ("accept_pct", J::pct(a.h_acc[f][b], a.h_n[f][b])),
                                ("mean_p_target", div(a.h_p[f][b], a.h_pn[f][b])),
                                ("mean_1_minus_tvd", div(a.h_tvd[f][b], a.h_tvdn[f][b])),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    };
    let draft_known: u64 = a.h_n[1][..6].iter().sum();
    J::o(vec![
        ("target_entropy_coverage_pct", J::pct(a.cov[0], reached)),
        (
            "mode",
            J::s(if a.cov[0] > 0 {
                "target_entropy"
            } else {
                "drafter_entropy_proxy"
            }),
        ),
        ("target", opt(a.cov[0] > 0, || table(0))),
        ("draft", opt(draft_known > 0, || table(1))),
    ])
}

fn survival_view(a: &Acc, s: &Surv, b: &Base, vd: f64) -> J {
    let alpha0 = if s.alpha[0].is_finite() {
        s.alpha[0]
    } else {
        1.0
    };
    J::o(vec![
        ("EL", J::f(s.el)),
        (
            "rows",
            J::A(
                (0..MAX_K)
                    .filter(|&j| a.depth[j] > 0)
                    .map(|j| {
                        J::o(vec![
                            ("depth", J::U(j as u64)),
                            ("reached", J::U(a.depth[j])),
                            ("marginal_accept_pct", J::pct(a.acc[j], a.rounds)),
                            ("conditional_accept_pct", J::f(100.0 * s.alpha[j])),
                            ("alpha_ratio", J::f(s.alpha[j] / alpha0)),
                            ("tail_EL", J::f(s.tail[j])),
                            ("weight", J::f(s.w[j])),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "cascade_waste",
            J::o(vec![
                (
                    "after_reject_rows_per_round",
                    div(a.after.iter().sum::<u64>() as f64, a.rounds),
                ),
                (
                    "wasted_row_fraction",
                    J::f((a.k_draft - a.k_acc) as f64 / (a.k_draft + a.rounds).max(1) as f64),
                ),
                ("wasted_verify_ms_per_round", J::f(b.v_ms - vd)),
            ]),
        ),
    ])
}

fn class_view(a: &Acc, reached: u64) -> J {
    opt(a.cov[3] > 0, || {
        J::o(vec![
            ("coverage_pct", J::pct(a.cov[3], reached)),
            (
                "order",
                J::A(CLASS_NAMES.iter().map(|n| J::s(*n)).collect()),
            ),
            (
                "matrix_rows_target_cols_draft",
                J::A(
                    a.cls
                        .iter()
                        .map(|row| J::A(row.iter().map(|n| J::U(*n)).collect()))
                        .collect(),
                ),
            ),
            (
                "rows",
                J::A(
                    (0..8)
                        .map(|c| {
                            let n: u64 = a.cls[c].iter().sum();
                            J::o(vec![
                                ("class", J::s(CLASS_NAMES[c])),
                                ("targets", J::U(n)),
                                ("class_mismatch_pct", J::pct(n - a.cls[c][c], n)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    })
}

/// Value-weighted rejection flamegraph: every first reject is charged `w[j]` accepted drafts per
/// round, i.e. itself plus the expected tail it cuts off. Returns the view and the drafts per round
/// recovered by fixing the top-1 and top-3 buckets.
fn vwrf(a: &Acc, s: &Surv, b: &Base) -> (J, [f64; 2]) {
    let proxy = a.cov[0] == 0;
    let n = s.n.max(1) as f64;
    let mut cells = Vec::new();
    for j in 0..MAX_K {
        for h in 0..VWF {
            if if proxy { h < HB } else { h >= HB || h == 6 } {
                continue;
            }
            for p in 0..64usize {
                let c = a.vwr[(j * VWF + h) * 64 + p];
                if c > 0 {
                    cells.push((c as f64 * s.w[j] / n, j, h, p, c));
                }
            }
        }
    }
    cells.sort_by(|x, y| y.0.total_cmp(&x.0));
    let total: f64 = cells.iter().map(|c| c.0).sum();
    let dmax = cells.iter().map(|c| c.0).fold(0.0, f64::max);
    let lost = |dl: f64| b.price(b.el + dl, b.v_ms, b.draft_ms) - b.toks;
    let hlabel = |h: usize| {
        if proxy {
            format!("draft H{}", H_LABELS[h - HB])
        } else {
            format!("H{}", H_LABELS[h])
        }
    };
    let bucket = |c: &(f64, usize, usize, usize, u64)| {
        J::o(vec![
            ("depth", J::U(c.1 as u64)),
            ("entropy", J::s(hlabel(c.2))),
            (
                "pair",
                J::s(format!("{}>{}", CLASS_SHORT[c.3 / 8], CLASS_SHORT[c.3 % 8])),
            ),
            ("events", J::U(c.4)),
            ("d_EL", J::f(c.0)),
            ("toks_per_s", J::f(lost(c.0))),
            ("share_pct", J::f(100.0 * c.0 / total.max(1e-300))),
        ])
    };
    let by_depth = J::A(
        (0..MAX_K)
            .filter(|&j| cells.iter().any(|c| c.1 == j))
            .map(|j| {
                let (mut dl, mut ev) = (0.0, 0u64);
                for c in cells.iter().filter(|c| c.1 == j) {
                    dl += c.0;
                    ev += c.4;
                }
                J::o(vec![
                    ("depth", J::U(j as u64)),
                    ("events", J::U(ev)),
                    ("d_EL", J::f(dl)),
                    ("toks_per_s", J::f(lost(dl))),
                    ("share_pct", J::f(100.0 * dl / total.max(1e-300))),
                    (
                        "bar",
                        J::s("\u{2588}".repeat((dl / dmax * 24.0).round() as usize)),
                    ),
                ])
            })
            .collect(),
    );
    let leak = [
        cells.first().map_or(0.0, |c| c.0),
        cells.iter().take(3).map(|c| c.0).sum(),
    ];
    let view = J::o(vec![
        (
            "entropy_level",
            J::s(if proxy {
                "drafter H(Q) proxy"
            } else {
                "target H(P)"
            }),
        ),
        ("rejections_bucketed", J::U(cells.iter().map(|c| c.4).sum())),
        ("d_EL_total", J::f(total)),
        ("toks_per_s_if_all_fixed", J::f(lost(total))),
        ("by_depth", by_depth),
        ("top10", J::A(cells.iter().take(10).map(bucket).collect())),
    ]);
    (view, leak)
}

/// MidVerify probe frontier over 24 thresholds of `mid_reject_logit`. Rows kept after the probe run
/// through the first flagged slot, so a false cut loses the rest of a live block.
fn frontier(t: &Trace, sel: &[u32], hw: &Hw, b: &Base) -> J {
    let mut sc: Vec<f32> = Vec::new();
    for &i in sel {
        sc.extend(
            t.slots_of(&t.rounds[i as usize])
                .iter()
                .filter(|x| x.mid_reject_logit.is_finite())
                .map(|x| x.mid_reject_logit),
        );
    }
    // Each threshold is a quantile of the scores, so the frontier rises from lenient to strict.
    sc.sort_by(f32::total_cmp);
    let (n, mut rows) = (sel.len().max(1) as f64, Vec::new());
    for q in 0..24 {
        let th = sc[q * sc.len() / 24];
        let (mut el, mut v, mut caught, mut false_cut, mut rejecting) =
            (0.0, 0.0, 0u64, 0u64, 0u64);
        for &i in sel {
            let r = t.rounds[i as usize];
            let (k, l) = (r.k_draft as usize, r.k_accepted as usize);
            let full = hw.v(k as f64 + 1.0);
            let j = t
                .slots_of(&r)
                .iter()
                .position(|x| x.mid_reject_logit.is_finite() && x.mid_reject_logit > th);
            rejecting += u64::from(l < k);
            el += match j {
                None => l as f64,
                Some(j) if j < l => {
                    false_cut += 1;
                    j as f64 + 1.0
                }
                Some(_) => {
                    caught += 1;
                    l as f64
                }
            };
            if let Some(j) = j {
                v += (1.0 - hw.f_pre) * (full - hw.v(j as f64 + 2.0));
            }
        }
        let verify = b.v_ms - v / n + hw.c_probe;
        let toks = b.price(el / n, verify, b.draft_ms);
        rows.push(J::o(vec![
            ("theta", J::f(th as f64)),
            ("recall_pct", J::pct(caught, rejecting)),
            ("false_cut_pct", J::pct(false_cut, n as u64)),
            ("EL", J::f(el / n)),
            ("verify_ms", J::f(verify)),
            ("toks_dec", J::f(toks)),
            ("gain_pct", J::f(100.0 * (toks / b.toks - 1.0))),
        ]));
    }
    J::A(rows)
}

fn max_gain(j: &J) -> f64 {
    match j {
        J::A(rows) => rows
            .iter()
            .map(|r| num_of(r, "gain_pct"))
            .fold(f64::NEG_INFINITY, f64::max),
        _ => f64::NEG_INFINITY,
    }
}

fn cbm_view(t: &Trace, sel: &[u32], a: &Acc, hw: &Hw, b: &Base, vd: f64) -> J {
    let n = sel.len().max(1) as f64;
    let committed: f64 = sel
        .iter()
        .map(|&i| t.rounds[i as usize].k_accepted as f64 + 1.0)
        .sum();
    let (mut cnt, mut ksum, mut waste) = ([0u64; MAX_K], [0f64; MAX_K], [0f64; MAX_K]);
    for &i in sel {
        let r = t.rounds[i as usize];
        let l = r.k_accepted as usize;
        if l < r.k_draft as usize {
            cnt[l] += 1;
            ksum[l] += r.k_draft as f64;
            waste[l] += hw.v(1.0 + r.k_draft as f64) - hw.v(l as f64 + 2.0);
        }
    }
    let gain = |rho: f64| {
        let (el, v) = (
            b.el * (1.0 - 0.125 * (1.0 - rho)),
            b.v_ms + rho * (1.0 - hw.f_pre) * (vd - b.v_ms) + hw.c_probe,
        );
        let toks = b.price(el, v, b.draft_ms);
        J::o(vec![
            ("recall", J::f(rho)),
            ("EL", J::f(el)),
            ("verify_ms", J::f(v)),
            ("toks_dec", J::f(toks)),
            ("gain_pct", J::f(100.0 * (toks / b.toks - 1.0))),
        ])
    };
    let envelope = J::A(
        [0.80, hw::PM_RECALL, 0.95, 1.00]
            .into_iter()
            .map(gain)
            .collect(),
    );
    let probe = (!a.mid.is_empty()).then(|| frontier(t, sel, hw, b));
    let roc_auc = probe.as_ref().map(|_| auc(&a.mid).unwrap_or(f64::NAN));
    let best = match &probe {
        Some(p) => max_gain(p),
        None => num_of(&gain(hw::PM_RECALL), "gain_pct"),
    };
    J::o(vec![
        (
            "wasted_ms_per_1k_tok",
            J::f(waste.iter().sum::<f64>() * 1000.0 / committed.max(1.0)),
        ),
        (
            "burn",
            J::A(
                (0..MAX_K)
                    .filter(|&j| cnt[j] > 0)
                    .map(|j| {
                        J::o(vec![
                            ("first_reject_depth", J::U(j as u64)),
                            ("round_share_pct", J::pct(cnt[j], n as u64)),
                            (
                                "dead_suffix_rows",
                                div(ksum[j] - (j as f64 + 1.0) * cnt[j] as f64, cnt[j]),
                            ),
                            ("after_reject_rows", J::U(a.after[j])),
                            (
                                "wasted_ms_per_1k_tok",
                                J::f(waste[j] * 1000.0 / committed.max(1.0)),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "m7",
            J::o(vec![
                (
                    "mode",
                    J::s(if probe.is_some() {
                        "probe"
                    } else {
                        "oracle_envelope"
                    }),
                ),
                ("roc_auc", roc_auc.map_or(J::N, J::f)),
                ("oracle_envelope", envelope),
                ("frontier", probe.unwrap_or(J::N)),
                ("go_threshold_pct", J::f(M7_GO_PCT)),
                ("go", J::B(best.is_finite() && best >= M7_GO_PCT)),
            ]),
        ),
        (
            "m10_recyclespec",
            J::o(vec![
                (
                    "survivor_headroom_pct",
                    opt(a.tf > 0, || J::pct(a.rec_ok, a.rec_n)),
                ),
                (
                    "note",
                    J::s(if a.tf > 0 {
                        ""
                    } else {
                        "n/a (requires teacher-forced capture)"
                    }),
                ),
            ]),
        ),
    ])
}

fn summary(a: &Acc, n: u64, reached: u64, topk: bool, prompt_tokens: bool, coupling: J) -> J {
    J::o(vec![
        ("rounds", J::U(n)),
        ("slots", J::U(a.k_draft)),
        ("reached_slots", J::U(reached)),
        ("k1_pct", J::pct(a.acc[0], a.depth[0])),
        ("EL", div(a.k_acc as f64, n)),
        ("drafts_per_round", div(a.k_draft as f64, n)),
        ("mean_verify_rows", div((a.k_draft + n) as f64, n)),
        ("accept_rate_pct", J::pct(a.k_acc, a.k_draft)),
        ("full_accept_pct", J::pct(a.full, n)),
        ("coupling", coupling),
        (
            "coverage_pct",
            J::o(vec![
                ("entropy_target", J::pct(a.cov[0], reached)),
                ("entropy_draft", J::pct(a.h_n[1].iter().sum(), reached)),
                ("p_target", J::pct(a.cov[1], reached)),
                ("tvd_exact", J::pct(a.cov[2], reached)),
                ("token_class", J::pct(a.cov[3], reached)),
                ("shortlist", J::pct(a.short[0], reached)),
                ("midprobe", J::pct(a.mid.len() as u64, reached)),
                ("gumbel", J::pct(a.gum.len() as u64, reached)),
                ("topk", if topk { J::f(100.0) } else { J::U(0) }),
                (
                    "prompt_tokens",
                    if prompt_tokens { J::f(100.0) } else { J::U(0) },
                ),
                ("recyclable_tf", J::pct(a.tf, a.rec_n)),
            ]),
        ),
    ])
}

/// Header as reported. `rounds` and `slots` are the counts actually recovered, which differ from
/// the header's own zero counts for a live stream.
pub fn header_json(h: &Header, rounds: u64, slots: u64, streaming: bool, tail: u64) -> J {
    let flags: Vec<J> = [
        (F_HAS_TOPK, "HAS_TOPK"),
        (F_HAS_MIDPROBE, "HAS_MIDPROBE"),
        (F_HAS_GUMBEL, "HAS_GUMBEL"),
        (F_HAS_VOCAB_CLASS, "HAS_VOCAB_CLASS"),
        (F_IS_TREE, "IS_TREE"),
        (F_IS_SAMPLED, "IS_SAMPLED"),
        (F_HAS_PROMPT_TOKENS, "HAS_PROMPT_TOKENS"),
        (F_STREAMING, "STREAMING"),
        (F_HAS_CUSTOM_V, "HAS_CUSTOM_V"),
        (F_FROM_SUMMARY, "FROM_SUMMARY"),
    ]
    .into_iter()
    .filter(|(f, _)| h.has(*f))
    .map(|(_, n)| J::s(n))
    .collect();
    J::o(vec![
        ("model_id", J::s(h.id(&h.model_id))),
        ("drafter_id", J::s(h.id(&h.drafter_id))),
        ("flags", J::A(flags)),
        ("vocab_size", J::U(h.vocab_size as u64)),
        ("n_prompts", J::U(h.n_prompts as u64)),
        ("hw_profile_id", J::U(h.hw_profile_id as u64)),
        ("max_k", J::U(h.max_k as u64)),
        ("topk_width", J::U(h.topk_width as u64)),
        ("temp_target", J::f(h.temp_target as f64)),
        ("top_p_target", J::f(h.top_p_target as f64)),
        ("temp_draft", J::f(h.temp_draft as f64)),
        ("top_p_draft", J::f(h.top_p_draft as f64)),
        ("n_rounds", J::U(rounds)),
        ("n_slots", J::U(slots)),
        ("n_prompt_tokens", J::U(h.n_prompt_tokens)),
        ("streaming", J::B(streaming)),
        ("truncated_tail_bytes", J::U(tail)),
    ])
}

/// The whole `dprf-report-v1` object. Views named in `views` (empty = all) are computed; the rest
/// stay null instead of being fabricated.
pub fn report(t: &Trace, sel: &[u32], hw: &Hw, views: &[String], boots: usize) -> J {
    let a = scan(t, sel);
    let (reached, s, b) = (
        a.depth.iter().sum::<u64>(),
        survival(&a),
        hw::base(t, sel, hw),
    );
    let vd = b.v_dyn;
    let on = |v: &str| views.is_empty() || views.iter().any(|x| x == "all" || x == v);
    let tree = tree_bounds(&a);
    let (vw, leak) = vwrf(&a, &s, &b);
    let m3 = sweep_m3::run(t, sel, &a.gum, &a.negent);
    let extra = Extra {
        opt: tree,
        k_min: a.k_min,
        k_max: a.k_max,
        m3_el: m3
            .as_ref()
            .and_then(|m| m.get("best"))
            .and_then(|x| x.get("EL"))
            .and_then(J::num),
        leak,
    };
    J::o(vec![
        ("schema_version", J::s("dprf-report-v1")),
        (
            "header",
            header_json(
                &t.hdr,
                t.rounds.len() as u64,
                t.slots.len() as u64,
                t.streaming,
                t.truncated_tail_bytes,
            ),
        ),
        (
            "summary",
            summary(
                &a,
                sel.len() as u64,
                reached,
                t.hdr.has(F_HAS_TOPK),
                t.hdr.has(F_HAS_PROMPT_TOKENS),
                sweep_m3::coupling(t, sel).unwrap_or(J::N),
            ),
        ),
        (
            "rank_waterfall",
            opt(on("waterfall"), || rank_view(&a, reached)),
        ),
        (
            "opt_tree",
            opt(on("optree"), || opt_tree_view(&a, &b, hw, &extra.opt)),
        ),
        (
            "entropy_buckets",
            opt(on("entropy"), || entropy_view(&a, reached)),
        ),
        (
            "survival",
            opt(on("survival"), || survival_view(&a, &s, &b, vd)),
        ),
        (
            "token_classes",
            opt(on("class"), || class_view(&a, reached)),
        ),
        (
            "prompt_copy",
            opt(on("shift") || on("copy"), || sam_shift::copy(t, sel)),
        ),
        ("m3_sweep", if on("m3") { m3.unwrap_or(J::N) } else { J::N }),
        (
            "whatif_hw",
            opt(on("whatif"), || hw::waterfall(t, sel, hw, &b, &extra)),
        ),
        ("vw_flamegraph", opt(on("vwrf"), || vw)),
        (
            "shift_detector",
            opt(on("shift"), || sam_shift::shift(t, sel, boots)),
        ),
        (
            "cascade_breaker",
            opt(on("cbm"), || cbm_view(t, sel, &a, hw, &b, vd)),
        ),
    ])
}
