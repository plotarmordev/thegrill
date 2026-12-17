//! Synthetic inputs only: wire layout, exact math, brute-force oracles, corrupt-input fuzzing and
//! the CLI's exit codes. No live endpoint, no real trace.

use std::borrow::Cow;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use drafter_deep_profiler::compare;
use drafter_deep_profiler::format::*;
use drafter_deep_profiler::hw::{self, Hw};
use drafter_deep_profiler::io;
use drafter_deep_profiler::json_out::{self, J};
use drafter_deep_profiler::passes::{self, Band, Rng};
use drafter_deep_profiler::sam_shift;
use drafter_deep_profiler::sweep_m3;

fn slot(j: usize, on_path: bool, accepted: bool) -> SlotRec {
    SlotRec {
        round_idx: 0,
        draft_tok: if accepted { 7 } else { 8 },
        target_tok: 7,
        target_rank_of_draft: 0,
        draft_rank_of_target: if accepted {
            1
        } else if on_path {
            3
        } else {
            0
        },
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
        slot_flags: (S_ACCEPTED * u8::from(accepted))
            | (S_FIRST_REJECT * u8::from(on_path && !accepted))
            | (S_AFTER_REJECT * u8::from(!on_path)),
        tok_class_pair: 0,
        reserved: 0,
    }
}

/// A chain round with `ka` accepted drafts out of `k`.
fn chain(i: usize, pid: u32, ka: usize, k: usize) -> (RoundRec, Vec<SlotRec>) {
    let slots: Vec<SlotRec> = (0..k)
        .map(|j| SlotRec {
            round_idx: i as u32,
            ..slot(j, j <= ka, j < ka)
        })
        .collect();
    let r = RoundRec {
        prompt_id: pid,
        anchor_pos: 100 + i as u32,
        slot_offset: (i * k) as u32,
        k_draft: k as u16,
        k_accepted: ka as u16,
        prompt_len: 100,
        ..RoundRec::default()
    };
    (r, slots)
}

fn make(
    rounds: Vec<RoundRec>,
    slots: Vec<SlotRec>,
    edit: impl FnOnce(&mut Trace<'static>),
) -> Trace<'static> {
    let mut t = Trace {
        hdr: Header {
            magic: *b"DPRF",
            version: VERSION,
            endian_bom: BOM,
            header_bytes: HEADER_BYTES as u32,
            vocab_size: 1000,
            n_prompts: rounds.iter().map(|r| r.prompt_id + 1).max().unwrap_or(0),
            max_k: rounds.iter().map(|r| r.k_draft).max().unwrap_or(0),
            n_rounds: rounds.len() as u64,
            n_slots: slots.len() as u64,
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
    };
    edit(&mut t);
    t
}

/// Exact geometric chain with p = 1/2 over four slots: 32 rounds accept 0 drafts, 16 accept 1,
/// 8 accept 2, 4 accept 3 and 4 accept all 4.
fn exact_half() -> Trace<'static> {
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for (ka, n) in [(0usize, 32usize), (1, 16), (2, 8), (3, 4), (4, 4)] {
        for _ in 0..n {
            let (r, s) = chain(rounds.len(), rounds.len() as u32 % 8, ka, 4);
            rounds.push(r);
            slots.extend(s);
        }
    }
    make(rounds, slots, |_| {})
}

fn all(t: &Trace) -> Vec<u32> {
    (0..t.rounds.len() as u32).collect()
}

fn report(t: &Trace, hw: &Hw) -> J {
    passes::report(t, &all(t), hw, &[], 200)
}

/// Path lookup where numeric components index arrays.
fn get<'a>(mut j: &'a J, path: &[&str]) -> &'a J {
    for p in path {
        j = match j {
            J::O(_) => j.get(p).unwrap_or(&J::N),
            J::A(items) => p
                .parse::<usize>()
                .ok()
                .and_then(|i| items.get(i))
                .unwrap_or(&J::N),
            _ => &J::N,
        };
    }
    j
}

/// The waterfall row named `step`.
fn step_row<'a>(r: &'a J, step: &str) -> &'a J {
    let J::A(rows) = r.get("whatif_hw").unwrap().get("rows").unwrap() else {
        panic!("rows")
    };
    rows.iter()
        .find(|row| row.get("step").and_then(J::str) == Some(step))
        .unwrap_or(&J::N)
}

fn num(j: &J, path: &[&str]) -> f64 {
    get(j, path)
        .num()
        .unwrap_or_else(|| panic!("{} is not a number: {:?}", path.join("."), get(j, path)))
}

fn sum_u(j: &J) -> u64 {
    match j {
        J::U(u) => *u,
        J::A(items) => items.iter().map(sum_u).sum(),
        J::O(pairs) => pairs.iter().map(|(_, v)| sum_u(v)).sum(),
        _ => 0,
    }
}

fn bytes_of<T>(items: &[T]) -> &[u8] {
    // SAFETY: test records are plain integers and floats.
    unsafe { std::slice::from_raw_parts(items.as_ptr() as *const u8, std::mem::size_of_val(items)) }
}

fn cli(args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_drafter-deep-profiler"))
        .args(args)
        .output()
        .expect("binary runs");
    assert!(
        std::os::unix::process::ExitStatusExt::signal(&out.status).is_none(),
        "aborted on {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ddp-test-{}-{}", std::process::id(), name));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn wire_layout_round_trips_through_pack() {
    let t = passes::geometric(0.7, 5, 300);
    let bytes = io::pack(&t);
    let h = Header::from_bytes(&bytes).unwrap();
    assert_eq!((h.n_rounds, h.n_slots, h.max_k), (300, 1500, 5));
    assert_eq!(h.rounds_offset as usize, HEADER_BYTES);
    assert_eq!(
        (h.slots_offset % 64, h.slots_offset as usize),
        (0, HEADER_BYTES + 300 * 32)
    );
    let back = io::parse(&bytes).unwrap();
    let key = |x: &SlotRec| {
        (
            x.draft_tok,
            x.slot_flags,
            x.parent_slot,
            x.draft_rank_of_target,
        )
    };
    assert_eq!(back.rounds.len(), 300);
    assert!(back.slots.iter().map(key).eq(t.slots.iter().map(key)));
    assert!(io::validate(&back).is_empty());
}

#[test]
fn wide_topk_traces_validate_and_feed_the_sampled_sweep() {
    let (round, slots) = chain(0, 0, 1, 1);
    let mut trace = make(vec![round], slots, |t| {
        t.hdr.flags |= F_IS_SAMPLED;
        t.hdr.temp_target = 0.7;
        t.hdr.top_p_target = 0.95;
    });
    for width in [64, 128, 129] {
        trace.hdr.topk_width = width;
        let mut records: Vec<_> = (0..width - 1)
            .map(|i| TopKRec {
                tok_id: 100 + u32::from(i),
                target_logp_t1: f32::NEG_INFINITY,
                draft_logp_t1: f32::NEG_INFINITY,
            })
            .collect();
        // All probability is in the last record, well beyond the old width-20 limit.
        records.push(TopKRec {
            tok_id: 7,
            target_logp_t1: 0.0,
            draft_logp_t1: 0.0,
        });
        trace.topk = Some(Cow::Owned(records));
        let bytes = io::pack(&trace);
        let parsed = io::parse(&bytes);
        if width == 129 {
            assert!(matches!(parsed, Err(e) if e.contains("topk_width 129 out of range")));
            continue;
        }
        let parsed = parsed.unwrap();
        assert!(io::validate(&parsed).is_empty());
        let sweep = sweep_m3::run(&parsed, &all(&parsed), &[], &[]).unwrap();
        assert_eq!(num(&sweep, &["stock", "block_EL"]), 1.0, "width {width}");
    }
}

/// Live-stream bytes: a streaming header, then `[RoundRec][SlotRec x k]` frames.
fn stream_bytes(t: &Trace) -> Vec<u8> {
    let mut out = io::pack(t)[..HEADER_BYTES].to_vec();
    out[6..8].copy_from_slice(&((t.hdr.flags | F_STREAMING) & !F_HAS_PROMPT_TOKENS).to_le_bytes());
    for r in t.rounds.iter() {
        out.extend_from_slice(bytes_of(std::slice::from_ref(r)));
        out.extend_from_slice(bytes_of(t.slots_of(r)));
    }
    out
}

#[test]
fn truncated_stream_keeps_every_complete_frame() {
    let t = passes::geometric(0.5, 3, 7);
    let full = stream_bytes(&t);
    let frame = 32 + 3 * 64;
    for cut in [
        0usize,
        4,
        HEADER_BYTES - 1,
        HEADER_BYTES,
        HEADER_BYTES + 31,
        HEADER_BYTES + frame,
        HEADER_BYTES + 3 * frame + 10,
        full.len() - 1,
    ] {
        match io::parse(&full[..cut]) {
            Ok(p) => {
                let whole = (cut - HEADER_BYTES) / frame;
                assert_eq!(p.rounds.len(), whole, "cut {cut}");
                assert_eq!(
                    p.truncated_tail_bytes as usize,
                    cut - HEADER_BYTES - whole * frame,
                    "cut {cut}"
                );
            }
            Err(e) => assert!(cut < HEADER_BYTES, "cut {cut} rejected: {e}"),
        }
    }
    assert_eq!(
        io::pack(&io::parse(&full).unwrap()),
        io::pack(&t),
        "packing a stream reproduces the sectioned file"
    );
    let mut misplaced = full.clone();
    misplaced[72..80].copy_from_slice(&256u64.to_le_bytes());
    assert!(
        matches!(io::parse(&misplaced), Err(e) if e.starts_with("streaming header puts the first round at 256")),
        "{:?}",
        io::parse(&misplaced).err()
    );
}

#[test]
fn corrupt_and_hostile_inputs_only_fail() {
    let good = io::pack(&passes::geometric(0.6, 4, 40));
    let mut cases: Vec<Vec<u8>> = Vec::new();
    let mut put = |at: usize, bytes: &[u8]| {
        let mut v = good.clone();
        v[at..at + bytes.len()].copy_from_slice(bytes);
        cases.push(v);
    };
    put(0, b"XPRF");
    put(4, &2u16.to_le_bytes());
    put(8, &0x0403_0201u32.to_le_bytes());
    put(12, &128u32.to_le_bytes());
    put(28, &21u16.to_le_bytes());
    put(26, &33u16.to_le_bytes());
    put(72, &193u64.to_le_bytes());
    put(72, &u64::MAX.to_le_bytes());
    put(56, &u64::MAX.to_le_bytes());
    put(48, &(u64::MAX / 32).to_le_bytes());
    put(HEADER_BYTES + 12, &40u16.to_le_bytes());
    put(HEADER_BYTES + 14, &9u16.to_le_bytes());
    put(HEADER_BYTES + 58, &0i16.to_le_bytes());
    cases.push(Vec::new());
    cases.push(good[..100].to_vec());
    for cut in (0..good.len()).step_by(37) {
        cases.push(good[..cut].to_vec());
    }
    for at in 0..HEADER_BYTES {
        let mut v = good.clone();
        v[at] ^= 0x80;
        cases.push(v);
    }
    let dir = tmp("corrupt");
    let hw = hw::builtin("m5u_q4").unwrap();
    let (mut rejected, mut accepted) = (0, 0);
    for (i, bytes) in cases.iter().enumerate() {
        let path = dir.join(format!("{i}.dprf"));
        fs::write(&path, bytes).unwrap();
        let (code, out) = cli(&["validate", path.to_str().unwrap(), "--json"]);
        let valid = json_out::parse(&out).unwrap().get("valid").cloned() == Some(J::B(true));
        match io::parse(bytes) {
            Ok(t) => {
                assert_eq!(
                    (code, valid),
                    (0, true),
                    "case {i}: library accepted, CLI did not"
                );
                let _ = report(&t, &hw);
                io::validate(&t);
                accepted += 1;
            }
            Err(e) => {
                assert_eq!(
                    (code, valid),
                    (2, false),
                    "case {i}: library rejected ({e}), CLI said otherwise"
                );
                rejected += 1;
            }
        }
    }
    assert!(
        rejected > 300 && accepted > 100,
        "{rejected} rejected, {accepted} accepted"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reports_are_strict_json_without_non_finite_numbers() {
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    for t in [passes::geometric(0.6, 7, 500), exact_half()] {
        let rep = report(&t, &hw);
        let text = json_out::to_text(&rep);
        assert!(
            !text.contains("NaN") && !text.contains("inf"),
            "non-finite number in output"
        );
        json_out::parse(&text).unwrap_or_else(|e| panic!("own output is not strict JSON: {e}"));
        for key in [
            "summary",
            "rank_waterfall",
            "opt_tree",
            "entropy_buckets",
            "survival",
            "token_classes",
            "m3_sweep",
            "whatif_hw",
            "vw_flamegraph",
            "shift_detector",
            "cascade_breaker",
            "prompt_copy",
        ] {
            assert!(rep.get(key).is_some(), "missing key {key}");
        }
        assert!(
            matches!(rep.get("prompt_copy"), Some(J::N)),
            "no prompt tokens: null, not fabricated"
        );
    }
}

#[test]
fn geometric_chain_is_exact() {
    let t = exact_half();
    let a = passes::scan(&t, &all(&t));
    let s = passes::survival(&a);
    assert_eq!(s.el, 0.9375);
    for j in 0..4 {
        let tail: f64 = (j + 1..4).map(|m| 0.5f64.powi(m as i32 + 1)).sum();
        assert!((s.alpha[j] - 0.5).abs() < 1e-12, "alpha {j}");
        assert!(
            (s.acc[j] - 0.5f64.powi(j as i32 + 1)).abs() < 1e-12,
            "marginal {j}"
        );
        assert!((s.tail[j] - tail).abs() < 1e-12, "tail {j}");
        assert!(
            (s.w[j] - hw::geom_e(0.5, 3 - j) - 1.0).abs() < 1e-12,
            "weight {j}"
        );
    }
    assert_eq!(
        (
            a.depth.iter().sum::<u64>(),
            a.acc.iter().sum::<u64>(),
            a.rej_rank.iter().sum::<u64>()
        ),
        (120, 60, 60)
    );
    assert_eq!(a.rej_rank[1], 60, "every first reject sits at draft rank 3");
    let rep = report(&t, &hw::builtin("m5u_q4").unwrap());
    let J::A(rows) = rep.get("survival").unwrap().get("rows").unwrap() else {
        panic!()
    };
    assert_eq!(rows.len(), 4);
    assert!((num(&rows[3], &["conditional_accept_pct"]) - 50.0).abs() < 1e-9);
}

#[test]
fn entropy_and_class_tables_are_conserved() {
    let mut t = passes::geometric(0.55, 6, 4000);
    let mut rng = Rng(7);
    for x in t.slots.to_mut().iter_mut() {
        x.entropy_target = (rng.f64() * 5.0) as f32;
        x.entropy_draft = (rng.f64() * 3.0) as f32;
        x.p_target_tok = rng.f64() as f32;
        x.tvd_exact = rng.f64() as f32;
        x.tok_class_pair = ((rng.below(8) as u8) << 4) | rng.below(8) as u8;
    }
    let a = passes::scan(&t, &all(&t));
    let reached: u64 = a.depth.iter().sum();
    assert_eq!(a.cls.iter().flatten().sum::<u64>(), a.cov[3]);
    assert_eq!(a.h_n[0].iter().sum::<u64>(), a.cov[0]);
    assert_eq!(
        a.h_n[1][..6].iter().sum::<u64>(),
        reached,
        "every slot has a drafter entropy"
    );
    let rejects: u64 = reached - a.k_acc;
    assert_eq!(a.h_rej[0][..6].iter().sum::<u64>(), rejects);
    let r = report(&t, &hw::builtin("gb10_ink_0069a").unwrap());
    let shares: f64 = (0..6)
        .map(|b| {
            num(
                &r,
                &[
                    "entropy_buckets",
                    "target",
                    "rows",
                    &b.to_string(),
                    "reject_share_pct",
                ],
            )
        })
        .sum();
    assert!(
        (shares - 100.0).abs() < 1e-3,
        "reject shares sum to {shares}"
    );
    assert_eq!(
        sum_u(
            r.get("token_classes")
                .unwrap()
                .get("matrix_rows_target_cols_draft")
                .unwrap()
        ),
        a.cov[3]
    );
    let slots: f64 = (0..6)
        .map(|b| {
            num(
                &r,
                &[
                    "entropy_buckets",
                    "target",
                    "rows",
                    &b.to_string(),
                    "slot_share_pct",
                ],
            )
        })
        .sum();
    assert!((slots - 100.0).abs() < 1e-3, "slot shares sum to {slots}");
}

#[test]
fn opt_tree_matches_brute_force() {
    /// Maximum accepted drafts of every prefix-closed tree with at most `b` nodes, by enumeration.
    fn brute(pi: &[[f64; 17]], depth: usize, ranks: usize) -> [f64; 16] {
        let (mut parent, mut p) = (vec![0usize], vec![1.0]);
        let (mut start, mut d) = (0usize, 0usize);
        while d < depth {
            let end = parent.len();
            for i in start..end {
                for r in 1..=ranks {
                    parent.push(i);
                    p.push(p[i] * pi[d][r]);
                }
            }
            (start, d) = (end, d + 1);
        }
        let mut best = [0.0f64; 16];
        fn walk(
            i: usize,
            chosen: &mut Vec<usize>,
            parent: &[usize],
            p: &[f64],
            best: &mut [f64; 16],
        ) {
            if i == parent.len() {
                let sum: f64 = chosen.iter().map(|&c| p[c]).sum();
                for b in chosen.len().saturating_sub(1)..16 {
                    best[b] = best[b].max(sum);
                }
                return;
            }
            walk(i + 1, chosen, parent, p, best);
            if parent[i] == 0 || chosen.contains(&parent[i]) {
                chosen.push(i);
                walk(i + 1, chosen, parent, p, best);
                chosen.pop();
            }
        }
        walk(1, &mut Vec::new(), &parent, &p, &mut best);
        best
    }
    let mut rng = Rng(99);
    for (depth, ranks) in [(3usize, 2usize), (2, 3), (1, 16)] {
        for _ in 0..25 {
            let mut pi = [[0.0; 17]; 32];
            for d in 0..depth {
                let raw: Vec<f64> = (0..ranks).map(|_| rng.f64() + 0.01).collect();
                let tot: f64 = raw.iter().sum();
                for (r, x) in raw.iter().enumerate() {
                    pi[d][r + 1] = x / tot;
                }
            }
            let (got, want) = (hw::opt_tree(&pi, depth).el, brute(&pi, depth, ranks));
            for b in 0..16 {
                assert!(
                    (got[b] - want[b]).abs() < 1e-12,
                    "depth {depth} ranks {ranks} budget {} got {} want {}",
                    b + 1,
                    got[b],
                    want[b]
                );
            }
        }
    }
    // when only rank 1 has mass the best tree of any budget is the chain
    let t = exact_half();
    let mut chain = passes::rank_pi(&passes::scan(&t, &all(&t)), 16);
    for d in chain.iter_mut() {
        d[2..].fill(0.0);
    }
    let el = hw::opt_tree(&chain, 4).el;
    assert!((el[3] - 0.9375).abs() < 1e-12 && (el[15] - 0.9375).abs() < 1e-12);
}

#[test]
fn leviathan_acceptance_is_exactly_one_minus_tvd() {
    let tk = |t: [f64; 2], d: [f64; 2]| {
        [
            TopKRec {
                tok_id: 7,
                target_logp_t1: t[0] as f32,
                draft_logp_t1: d[0] as f32,
            },
            TopKRec {
                tok_id: 9,
                target_logp_t1: t[1] as f32,
                draft_logp_t1: d[1] as f32,
            },
        ]
    };
    let (l, m, h) = ((0.7f64).ln(), (0.3f64).ln(), (0.5f64).ln());
    assert_eq!(
        sweep_m3::leviathan(&tk([l, m], [l, m]), 1.0, 1.0, 1.0, 1.0),
        Some(1.0)
    );
    assert!(
        (sweep_m3::leviathan(&tk([l, m], [h, h]), 1.0, 1.0, 1.0, 1.0).unwrap() - 0.8).abs() < 1e-6,
        "1 - TVD of (0.7, 0.3) against (0.5, 0.5)"
    );
    assert!(
        (sweep_m3::leviathan(
            &tk([l, m], [(0.9f64).ln(), (0.1f64).ln()]),
            1.0,
            1.0,
            1.0,
            0.7
        )
        .unwrap()
            - 0.7)
            .abs()
            < 1e-6,
        "the draft nucleus keeps only its top token"
    );
    assert_eq!(sweep_m3::leviathan(&[], 1.0, 1.0, 1.0, 1.0), None);
    // A sampled chain of three slots with P == Q accepts every slot under both couplings, and a
    // sharper draft at tau_d = 0.8 gives the geometric sum of its overlap with the target.
    let n = 400;
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for i in 0..n {
        let (r, s) = chain(i, 0, 3, 3);
        rounds.push(r);
        slots.extend(s);
    }
    let t = make(rounds, slots, |t| {
        t.hdr.flags |= F_HAS_TOPK | F_IS_SAMPLED;
        t.hdr.topk_width = 2;
        t.hdr.temp_target = 1.0;
        t.hdr.top_p_target = 1.0;
        t.topk = Some(Cow::Owned(
            (0..n * 3).flat_map(|_| tk([l, m], [l, m])).collect(),
        ));
    });
    let m3 = sweep_m3::run(&t, &all(&t), &[], &[]).unwrap();
    assert!((num(&m3, &["stock", "leviathan_EL"]) - 3.0).abs() < 1e-9);
    assert!((num(&m3, &["stock", "block_EL"]) - 3.0).abs() < 1e-9);
    let a = sweep_m3::leviathan(&tk([l, m], [l, m]), 1.0, 1.0, 0.8, 1.0).unwrap();
    assert!((num(&m3, &["leviathan_EL", "6", "5"]) - (a + a * a + a * a * a)).abs() < 1e-9);
    assert!(
        num(&m3, &["block_EL", "6", "5"]) >= num(&m3, &["leviathan_EL", "6", "5"]) - 0.02,
        "block verification is never below Leviathan"
    );
    assert_eq!(
        json_out::to_text(&m3),
        json_out::to_text(&sweep_m3::run(&t, &all(&t), &[], &[]).unwrap()),
        "Monte-Carlo is deterministic"
    );
    let plain = make(t.rounds.to_vec(), t.slots.to_vec(), |u| {
        u.hdr.flags |= F_IS_SAMPLED
    });
    assert_eq!(
        sweep_m3::run(&plain, &all(&plain), &[], &[]),
        None,
        "no TopKRec: null, never fabricated"
    );
}

#[test]
fn sam_prompt_copy_ceiling() {
    // The prompt is three rounds of 1..8 and every generated token repeats that period, so the
    // n-gram ending at each target is in the prompt once n generated tokens exist before it.
    let mut t = passes::geometric(0.9, 3, 6);
    let prompt: Vec<u32> = (0..24).map(|i| i % 8 + 1).collect();
    for (i, x) in t.slots.to_mut().iter_mut().enumerate() {
        x.target_tok = i as u32 % 8 + 1;
        x.draft_tok = x.target_tok;
        x.slot_flags = S_ACCEPTED;
    }
    for (i, r) in t.rounds.to_mut().iter_mut().enumerate() {
        r.k_accepted = 3;
        r.prompt_id = 0;
        r.anchor_pos = 23 + i as u32 * 3;
        r.prompt_len = 24;
    }
    let gen: Vec<u32> = t.slots.iter().map(|x| x.target_tok).collect();
    t.spans = Cow::Owned(vec![PromptSpan {
        prompt_id: 0,
        tok_offset: 0,
        prompt_len: 24,
        total_len: (24 + gen.len()) as u32,
    }]);
    t.prompt_toks = Cow::Owned(prompt.iter().chain(gen.iter()).copied().collect());
    t.hdr.flags |= F_HAS_PROMPT_TOKENS;
    let c = sam_shift::copy(&t, &all(&t));
    for n in 1..=4usize {
        assert!(
            (num(
                &c,
                &["prompt_only", &(n - 1).to_string(), "copy_ceiling_pct"]
            ) - (19 - n) as f64 / 18.0 * 100.0)
                .abs()
                < 1e-9,
            "n {n}"
        );
        assert!(
            num(&c, &["context", &(n - 1).to_string(), "copy_ceiling_pct"])
                >= num(
                    &c,
                    &["prompt_only", &(n - 1).to_string(), "copy_ceiling_pct"]
                )
        );
    }
    assert_eq!(num(&c, &["prompt_only", "0", "copy_ceiling_pct"]), 100.0);
    // a generated stream from a disjoint vocabulary cannot be copied from the prompt
    for (i, x) in t.slots.to_mut().iter_mut().enumerate() {
        x.target_tok = 500 + i as u32;
        x.draft_tok = x.target_tok;
    }
    let gen: Vec<u32> = t.slots.iter().map(|x| x.target_tok).collect();
    t.prompt_toks = Cow::Owned(prompt.iter().chain(gen.iter()).copied().collect());
    let c = sam_shift::copy(&t, &all(&t));
    for n in 0..4 {
        assert_eq!(
            num(&c, &["prompt_only", &n.to_string(), "copy_ceiling_pct"]),
            0.0
        );
        assert_eq!(
            num(&c, &["context", &n.to_string(), "copy_ceiling_pct"]),
            0.0
        );
    }
    let bare = passes::geometric(0.5, 2, 3);
    assert_eq!(sam_shift::copy(&bare, &all(&bare)), J::N);
}

#[test]
fn auc_is_exact_with_ties_and_linear_above_50k() {
    assert_eq!(passes::auc(&[(1.0, true), (1.0, false)]), Some(0.5));
    assert_eq!(
        passes::auc(&[(9.0, true), (1.0, true), (-1.0, false)]),
        Some(1.0)
    );
    assert_eq!(passes::auc(&[(1.0, true), (1.0, true)]), None);
    assert_eq!(passes::auc(&[]), None);
    let mut rng = Rng(3);
    let scores: Vec<(f32, bool)> = (0..80_000)
        .map(|_| ((rng.word() % 50) as f32, rng.f64() < 0.4))
        .collect();
    let mut sorted = scores.clone();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut exact = 0.0;
    let mut i = 0;
    let (mut pos, mut neg) = (0.0f64, 0.0f64);
    while i < sorted.len() {
        let mut j = i + 1;
        while j < sorted.len() && sorted[j].0 == sorted[i].0 {
            j += 1;
        }
        let p = (i..j).filter(|&k| sorted[k].1).count() as f64;
        let n = (j - i) as f64 - p;
        exact += p * (neg + n / 2.0);
        pos += p;
        neg += n;
        i = j;
    }
    exact /= pos * neg;
    let binned = passes::auc(&scores).unwrap();
    assert!(
        (exact - binned).abs() < 5e-4,
        "exact {exact} binned {binned}"
    );
    let probe: Vec<(f32, bool)> = (0..100)
        .map(|i| (if i % 3 == 0 { 10.0 } else { -10.0 }, i % 3 == 0))
        .collect();
    assert_eq!(passes::auc(&probe), Some(1.0), "a perfect probe scores 1.0");
}

#[test]
fn adaptive_drafts_do_not_price_a_survivor_only_chain() {
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for (k, ka) in [(0, 0), (1, 0), (4, 4), (4, 1)] {
        let (mut r, s) = chain(rounds.len(), 0, ka, k);
        r.slot_offset = slots.len() as u32;
        r.verify_us = 40_000;
        rounds.push(r);
        slots.extend(s);
    }
    let t = make(rounds, slots, |_| {});
    for sel in [&[0, 1, 2, 3][..], &[1, 2, 3], &[0]] {
        let r = passes::report(&t, sel, &hw, &["optree".into(), "whatif".into()], 0);
        assert_eq!(
            get(&r, &["opt_tree", "status"]).str(),
            Some("invalid_dynamic_k")
        );
        assert_eq!(
            get(&r, &["whatif_hw", "opt_tree_status"]).str(),
            Some("invalid_dynamic_k")
        );
        assert!(matches!(step_row(&r, "4_opt_tree"), J::N));
    }
    let r = report(&t, &hw);
    assert_eq!(num(&r, &["opt_tree", "chain_EL"]), 1.25);
    assert_eq!(
        step_row(&r, "2_static_k_star")
            .get("status")
            .and_then(J::str),
        Some("lower_bound")
    );
    let saved = (hw.v(5.0) - hw.v(3.0)) / 4.0;
    let verify = |step| num(step_row(&r, step), &["verify_ms"]);
    assert!((verify("3_oracle_dynamic_k") - (40.0 - saved)).abs() < 1e-9);
    assert!(
        (verify("5_midverify_shed_oracle") - (40.0 - (1.0 - hw.f_pre) * saved + hw.c_probe)).abs()
            < 1e-9
    );
}

#[test]
fn fixed_seven_chain_keeps_exact_two_node_price() {
    // Reconstruct the 352-round survival histogram; spread misses over low-probability ranks.
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for (ka, count) in [129, 97, 52, 38, 16, 9, 2, 9].into_iter().enumerate() {
        for i in 0..count {
            let (r, mut s) = chain(rounds.len(), 0, ka, 7);
            if ka < 7 {
                s[ka].draft_rank_of_target = 2 + i % 15;
            }
            rounds.push(r);
            slots.extend(s);
        }
    }
    let t = make(rounds, slots, |_| {});
    let r = report(&t, &hw::builtin("gb10_ink_0069a").unwrap());
    for step in ["2_static_k_star", "4_opt_tree"] {
        let row = step_row(&r, step);
        assert_eq!(get(row, &["status"]).str(), Some("exact"));
        assert!((num(row, &["toks_dec"]) - 66.540).abs() < 0.0005);
    }
    let row = step_row(&r, "4_opt_tree");
    assert_eq!(num(row, &["nodes"]), 2.0);
    assert_eq!(num(row, &["max_fanout"]), 1.0);
    assert!(matches!(get(row, &["is_chain"]), J::B(true)));
}

#[test]
fn first_reject_value_counts_reach_once() {
    // Synthetic chains from the depth histogram: reached and accepted, not trace contents.
    let counts = [
        (13185, 9042),
        (5844, 4147),
        (1952, 1441),
        (550, 445),
        (242, 176),
        (79, 65),
        (27, 25),
        (5, 5),
        (4, 2),
        (2, 1),
        (0, 0),
    ];
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    let mut prev = 14241;
    for (j, (reached, accepted)) in counts.into_iter().enumerate() {
        for i in accepted..prev {
            let (mut r, mut s) = chain(rounds.len(), 0, j, j + usize::from(i < reached));
            r.slot_offset = slots.len() as u32;
            if i < reached {
                s[j].entropy_draft = 1.5;
            }
            rounds.push(r);
            slots.extend(s);
        }
        prev = accepted;
    }
    let t = make(rounds, slots, |_| {});
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    let r = passes::report(&t, &all(&t), &hw, &["vwrf".into()], 0);
    let share = |i| num(&r, &["vw_flamegraph", "by_depth", i, "share_pct"]);
    assert!((num(&r, &["vw_flamegraph", "d_EL_total"]) - 0.750).abs() < 0.001);
    assert!((share("0") - 65.9).abs() < 0.05);
    assert!((share("1") - 24.2).abs() < 0.05);
    // Adding the displayed shares gives 90.1%; aggregate before rounding.
    assert!((share("0") + share("1") - 90.017487).abs() < 1e-6);
}

#[test]
fn waterfall_prices_the_exact_formula() {
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    let t = passes::geometric(0.8, 4, 5000);
    let r = report(&t, &hw);
    let el = num(&r, &["whatif_hw", "rows", "0", "EL"]);
    assert!((num(&r, &["whatif_hw", "rows", "0", "verify_ms"]) - hw.v(5.0)).abs() < 1e-6);
    let toks = 1000.0 * (1.0 + el) / (hw.v(5.0) + hw.draft_ms + hw.absorb_ms);
    assert!((num(&r, &["whatif_hw", "rows", "0", "toks_dec"]) - toks).abs() < 1e-6);
    assert!(
        (num(&r, &["whatif_hw", "rows", "0", "wall256"]) - hw::wall256(toks, hw.h_prefill_s)).abs()
            < 1e-6
    );
    assert!(
        num(&r, &["whatif_hw", "rows", "2", "verify_ms"])
            < num(&r, &["whatif_hw", "rows", "0", "verify_ms"]),
        "oracle FineLanding verifies fewer rows"
    );
    assert_eq!(num(step_row(&r, "9_zero_draft_cost"), &["draft_ms"]), 0.0);
    assert!(num(step_row(&r, "9_zero_draft_cost"), &["gain_pct"]) > 0.0);
    assert_eq!(
        num(step_row(&r, "5_midverify_shed_oracle"), &["recall"]),
        1.0
    );
    assert!(num(step_row(&r, "4_opt_tree"), &["nodes"]) >= 1.0);
    assert!(num(&r, &["whatif_hw", "rows", "0", "gain_pct"]) < 1e-9);
    let curve = Hw {
        name: String::new(),
        knots: vec![(1.0, 10.0), (3.0, 30.0)],
        draft_ms: 1.0,
        absorb_ms: 0.0,
        f_pre: 0.3,
        c_probe: 0.1,
        h_prefill_s: 0.0,
        source: String::new(),
    };
    assert_eq!(
        (curve.v(0.0), curve.v(2.0), curve.v(3.0), curve.v(5.0)),
        (10.0, 20.0, 30.0, 50.0),
        "clamp, interpolate, extrapolate"
    );
    assert_eq!(
        (hw::tps(1.5, 20.0, 5.0, 5.0), hw::wall256(500.0, 0.112)),
        (2500.0 / 30.0, 256.0 / (0.112 + 0.512))
    );
}

#[test]
fn compare_of_identical_traces_is_zero() {
    let t = passes::geometric(0.7, 4, 600);
    let hw = hw::builtin("m5u_ink_live").unwrap();
    let c = compare::run(&t, &t, &hw, 300, false).unwrap();
    assert_eq!(
        (
            num(&c, &["paired", "delta_EL"]),
            num(&c, &["paired", "delta_k1_pp"]),
            num(&c, &["paired", "delta_toks"])
        ),
        (0.0, 0.0, 0.0)
    );
    assert_eq!(
        (
            num(&c, &["paired", "ci95_delta_EL", "0"]),
            num(&c, &["paired", "ci95_delta_EL", "1"])
        ),
        (0.0, 0.0)
    );
    assert_eq!(
        num(&c, &["oracle_union", "round_level_EL"]),
        num(&c, &["paired", "EL_a"])
    );
    assert_eq!(
        num(&c, &["oracle_union", "slot_level_EL"]),
        num(&c, &["paired", "EL_a"])
    );
    assert_eq!(num(&c, &["matched", "pct_of_a"]), 100.0);
    let other = passes::geometric(0.2, 4, 600);
    let joined = compare::run(&t, &other, &hw, 50, false).unwrap();
    assert!(
        num(&joined, &["paired", "delta_EL"]) > 1.0,
        "0.7 chain beats 0.2 chain by a wide margin"
    );
    let disjoint = make(
        other
            .rounds
            .iter()
            .copied()
            .map(|mut r| {
                r.prompt_id = 900;
                r
            })
            .collect(),
        other.slots.to_vec(),
        |_| {},
    );
    assert!(compare::run(&t, &disjoint, &hw, 50, false)
        .unwrap_err()
        .contains("--allow-partial"));
    assert_eq!(
        num(
            &compare::run(&t, &disjoint, &hw, 50, true).unwrap(),
            &["matched", "slots"]
        ),
        0.0
    );
}

#[test]
fn cli_exit_codes_flags_and_curves() {
    let dir = tmp("cli");
    let t = passes::geometric(0.75, 3, 900);
    let path = dir.join("g.dprf");
    fs::write(&path, io::pack(&t)).unwrap();
    assert_eq!(cli(&[]).0, 1);
    assert_eq!(cli(&["profile"]).0, 1);
    assert_eq!(cli(&["nope"]).0, 1);
    assert_eq!(
        cli(&["profile", dir.join("missing.dprf").to_str().unwrap()]).0,
        1
    );
    let bad = dir.join("bad.dprf");
    fs::write(&bad, b"DPRF garbage").unwrap();
    assert_eq!(cli(&["profile", bad.to_str().unwrap()]).0, 2);
    assert_eq!(cli(&["validate", bad.to_str().unwrap()]).0, 2);
    assert_eq!(cli(&["validate", path.to_str().unwrap()]).0, 0);
    assert_eq!(cli(&["selftest"]).0, 0);
    assert_eq!(cli(&["--help"]).0, 0);
    assert!(cli(&["schema", "--json"]).1.contains("dprf-schema-v1"));
    let prof = cli(&["profile", path.to_str().unwrap(), "--json", "--timing"]).1;
    assert!(prof.contains("\"elapsed_ms\"") && json_out::parse(&prof).is_ok());
    assert!(
        !cli(&["profile", path.to_str().unwrap(), "--json"])
            .1
            .contains("timing"),
        "JSON is deterministic by default"
    );
    assert_eq!(
        cli(&["profile", path.to_str().unwrap(), "--hw", "all"]).0,
        1
    );
    assert_eq!(
        cli(&["profile", path.to_str().unwrap(), "--views", "nope"]).0,
        1
    );
    let what = cli(&["whatif", path.to_str().unwrap(), "--hw", "all", "--json"]).1;
    let parsed = json_out::parse(&what).unwrap();
    let J::A(every) = parsed.get("whatif_hw").unwrap() else {
        panic!()
    };
    assert_eq!(every.len(), 6);
    assert_eq!(
        cli(&["profile", path.to_str().unwrap(), "--band", "prefix_0_47"]).0,
        0
    );
    assert_eq!(
        cli(&["profile", path.to_str().unwrap(), "--band", "tail_256p"]).0,
        0
    );
    let unknown_pos = dir.join("nopos.dprf");
    fs::write(
        &unknown_pos,
        io::pack(&make(
            t.rounds
                .iter()
                .copied()
                .map(|mut r| {
                    r.prompt_len = 0;
                    r
                })
                .collect(),
            t.slots.to_vec(),
            |_| {},
        )),
    )
    .unwrap();
    assert_eq!(
        cli(&[
            "profile",
            unknown_pos.to_str().unwrap(),
            "--band",
            "body_48_255"
        ])
        .0,
        1,
        "bands need a prompt length"
    );
    // --curve: a TensorFold profile.json and a plain table price identically
    let profile_json = dir.join("profile.json");
    fs::write(&profile_json, r#"{"verify_wall_ms_by_rows":{"1":{"n":9,"median_ms":10},"3":{"n":4,"median_ms":30}},"draft_pass_gpu_ms":{"0":{"n":3,"median_ms":1.25}},"absorb_wall_ms_by_committed_rows":{"2":{"n":3,"median_ms":0.5},"4":{"n":1,"median_ms":0.9}}}"#).unwrap();
    let table = dir.join("table.json");
    fs::write(
        &table,
        r#"{"v_ms":[10,20,30],"draft_ms":1.25,"absorb_ms":0.6}"#,
    )
    .unwrap();
    let (a, b) = (
        cli(&[
            "whatif",
            path.to_str().unwrap(),
            "--json",
            "--curve",
            profile_json.to_str().unwrap(),
        ])
        .1,
        cli(&[
            "whatif",
            path.to_str().unwrap(),
            "--json",
            "--curve",
            table.to_str().unwrap(),
        ])
        .1,
    );
    let base = |text: &str| {
        num(
            &json_out::parse(text).unwrap(),
            &["whatif_hw", "rows", "0", "toks_dec"],
        )
    };
    let expect = hw::tps(
        num(
            &report(&t, &hw::builtin("gb10_ink_0069a").unwrap()),
            &["summary", "EL"],
        ),
        40.0,
        1.25,
        0.6,
    );
    assert!(
        (base(&a) - expect).abs() < 1e-6 && (base(&b) - expect).abs() < 1e-6,
        "{} {} vs {expect}",
        base(&a),
        base(&b)
    );
    assert_eq!(
        cli(&[
            "whatif",
            path.to_str().unwrap(),
            "--curve",
            path.to_str().unwrap()
        ])
        .0,
        1,
        "a trace is not a curve"
    );
    assert_eq!(
        cli(&["profile", path.to_str().unwrap(), "--hw", "made_up"]).0,
        1
    );
    let packed = dir.join("packed.dprf");
    assert_eq!(
        cli(&[
            "pack",
            path.to_str().unwrap(),
            "-o",
            packed.to_str().unwrap()
        ])
        .0,
        0
    );
    assert_eq!(fs::read(&packed).unwrap(), io::pack(&t));
    assert_eq!(
        cli(&["pack", path.to_str().unwrap(), "-o", path.to_str().unwrap()]).0,
        1,
        "refuses to overwrite its input"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bands_follow_generated_position() {
    let mut t = passes::geometric(0.5, 2, 64);
    for (i, r) in t.rounds.to_mut().iter_mut().enumerate() {
        r.prompt_len = 10;
        r.anchor_pos = 10 + i as u32 * 8;
    }
    assert_eq!(passes::select(&t, Band::All).unwrap().len(), 64);
    assert_eq!(
        passes::select(&t, Band::Prefix).unwrap().len(),
        6,
        "gen_pos 0..47"
    );
    assert_eq!(
        passes::select(&t, Band::Body).unwrap().len(),
        26,
        "gen_pos 48..255"
    );
    assert_eq!(
        passes::select(&t, Band::Tail).unwrap().len(),
        32,
        "gen_pos 256+"
    );
    for r in t.rounds.to_mut().iter_mut() {
        r.prompt_len = 0;
    }
    assert!(passes::select(&t, Band::Body).is_err());
    assert!(Band::parse("nowhere").is_err());
}

/// Rounds of three drafts, each with `ka` accepted, where every slot that is not accepted gets
/// `mark` applied: first rejects keep their default rank 3 until `mark` changes it.
fn marked(ka: &[usize], mark: impl Fn(usize, &mut SlotRec)) -> Trace<'static> {
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for (i, &ka) in ka.iter().enumerate() {
        let (r, mut s) = chain(i, 7, ka, 3);
        for x in s.iter_mut().filter(|x| x.slot_flags & S_ACCEPTED == 0) {
            mark(i, x);
        }
        rounds.push(r);
        slots.extend(s);
    }
    make(rounds, slots, |_| {})
}

#[test]
fn tree_bounds_bracket_ranks_known_only_roughly() {
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    let kas = [0usize, 0, 0, 1, 2, 0, 1];
    let ranks = [2u32, 3, 4, 8, 9, 16, 20];
    let exact = marked(&kas, |i, x| x.draft_rank_of_target = ranks[i]);
    // the same trace with the six ranks inside the top-128 known only as "somewhere in the top-128"
    let flagged = marked(&kas, |i, x| {
        if ranks[i] < 20 {
            (x.draft_rank_of_target, x.slot_flags) = (0, x.slot_flags | S_IN_TOP128);
        }
    });
    let blind = marked(&kas, |_, x| x.draft_rank_of_target = 0);
    let (rx, rf, rb) = (
        report(&exact, &hw),
        report(&flagged, &hw),
        report(&blind, &hw),
    );
    let el = |r: &J, key: &str, b: usize| num(r, &["opt_tree", key, &b.to_string()]);
    assert_eq!(
        get(&rx, &["opt_tree", "status"]).str(),
        Some("independence_upper_bound")
    );
    assert_eq!(get(&rf, &["opt_tree", "status"]).str(), Some("lower_bound"));
    assert_eq!(
        get(&rf, &["opt_tree", "rank_bounded_slots"]).num(),
        Some(6.0)
    );
    for b in 0..16 {
        let (lo, x, hi) = (
            el(&rf, "EL_lower_by_budget", b),
            el(&rx, "EL_by_budget", b),
            el(&rf, "EL_upper_by_budget", b),
        );
        assert!(
            lo <= x + 1e-12 && x <= hi + 1e-12,
            "budget {}: lower {lo} exact {x} upper {hi}",
            b + 1
        );
    }
    assert!(matches!(
        get(&rx, &["rank_waterfall", "recall_is_lower_bound"]),
        J::B(false)
    ));
    assert_eq!(
        step_row(&rf, "4_opt_tree").get("status").and_then(J::str),
        Some("lower_bound")
    );
    assert_eq!(
        get(&rx, &["opt_tree", "rows", "0", "status"]).str(),
        Some("exact")
    );
    // no rank and no shortlist status on any miss: nothing is priced and recall is a stated lower bound
    assert!(
        matches!(get(&rb, &["opt_tree", "EL_by_budget"]), J::N)
            && matches!(step_row(&rb, "4_opt_tree"), J::N)
    );
    assert_eq!(
        get(&rb, &["opt_tree", "note"])
            .str()
            .unwrap()
            .chars()
            .take(12)
            .collect::<String>(),
        "7 rejects ca"
    );
    assert!(matches!(
        get(&rb, &["rank_waterfall", "recall_is_lower_bound"]),
        J::B(true)
    ));
    assert!(matches!(get(&rb, &["rank_waterfall", "gt_u384_pct"]), J::N));
}

#[test]
fn rescue_tally_matches_hand_count() {
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    // B accepts where A misses in rounds 0 and 3, holds A's target in its top-128 in rounds 1 and
    // 5, and knows nothing in round 2. A reports no shortlist at all, so its rescue of B is known
    // only where A itself accepted (rounds 4 and 5).
    let a = marked(&[0, 0, 0, 1, 3, 2], |_, x| x.draft_rank_of_target = 0);
    let b = marked(&[1, 0, 0, 2, 0, 1], |i, x| {
        x.draft_rank_of_target = 0;
        if i == 1 || i == 5 {
            x.slot_flags |= S_IN_TOP128;
        }
    });
    let c = compare::run(&a, &b, &hw, 50, false).unwrap();
    let row = |name: &str, key: &str| num(&c, &[name, key]);
    let keys = [
        "misses",
        "other_proposed_target_pct",
        "target_in_other_top128_pct",
        "shortlist_known_pct",
        "el_floor_if_first_miss_rescued",
    ];
    let third = 100.0 / 3.0;
    for (name, want) in [
        (
            "rescue_of_a_misses_by_b",
            [5.0, 40.0, 80.0, 100.0, 1.0 + 4.0 / 6.0],
        ),
        ("rescue_of_b_misses_by_a", [6.0, third, third, third, 1.0]),
    ] {
        for (key, w) in keys.into_iter().zip(want) {
            assert!(
                (row(name, key) - w).abs() < 1e-9,
                "{name}.{key} = {} want {w}",
                row(name, key)
            );
        }
    }
}

#[test]
fn rounds_without_a_prompt_length_still_profile() {
    let t = exact_half();
    let blind = make(t.rounds.to_vec(), t.slots.to_vec(), |x| {
        for r in x.rounds.to_mut().iter_mut() {
            r.prompt_len = 0;
        }
    });
    assert_eq!(
        passes::select(&blind, Band::All).unwrap().len(),
        64,
        "the default band keeps rounds whose prompt_len is unknown"
    );
    assert!(
        passes::select(&blind, Band::Body).is_err(),
        "a position band still needs the prompt length"
    );
    let hw = hw::builtin("m5u_ink_live").unwrap();
    assert_eq!(
        num(&report(&blind, &hw), &["summary", "EL"]),
        num(&report(&t, &hw), &["summary", "EL"])
    );
}

#[test]
fn summary_trace_labels_its_bounds() {
    let t = exact_half();
    let hw = hw::builtin("gb10_ink_0069a").unwrap();
    let plain = report(&t, &hw);
    let summary = report(
        &make(t.rounds.to_vec(), t.slots.to_vec(), |x| {
            x.hdr.flags |= F_FROM_SUMMARY
        }),
        &hw,
    );
    assert!(
        matches!(get(&summary, &["header", "flags"]), J::A(list) if list.iter().any(|f| f.str() == Some("FROM_SUMMARY"))),
        "the header names the flag"
    );
    assert_eq!(sum_u(get(&summary, &["header", "n_rounds"])), 64);
    for (step, summary_status, plain_status) in [
        ("2_static_k_star", "lower_bound", "exact"),
        ("3_oracle_dynamic_k", "upper_bound", "oracle"),
        ("5_midverify_shed_oracle", "upper_bound", "oracle"),
    ] {
        assert_eq!(
            step_row(&summary, step).get("status").and_then(J::str),
            Some(summary_status),
            "{step} carries its bound"
        );
        assert_eq!(
            step_row(&plain, step).get("status").and_then(J::str),
            Some(plain_status),
            "{step} on a measured trace"
        );
        assert_eq!(
            step_row(&summary, step).get("toks_dec"),
            step_row(&plain, step).get("toks_dec"),
            "the label changes nothing else"
        );
    }
    assert_eq!(
        step_row(&summary, "1_baseline")
            .get("status")
            .and_then(J::str),
        Some("measured")
    );
    // no entropy on the rejects: nothing was bucketed, so no recovery row is invented
    assert!(
        matches!(step_row(&plain, "7_top1_bucket_recovery"), J::N)
            && matches!(step_row(&plain, "8_top3_bucket_recovery"), J::N)
    );
}

#[test]
fn sampling_law_follows_tokens_not_record_order() {
    let rec = |(tok, t, d): (u32, f64, f64)| TopKRec {
        tok_id: tok,
        target_logp_t1: t.ln() as f32,
        draft_logp_t1: d.ln() as f32,
    };
    let sorted = [rec((7, 0.5, 0.1)), rec((9, 0.3, 0.6)), rec((11, 0.2, 0.3))];
    // the least likely target sits first in the file
    let shuffled = [rec((11, 0.2, 0.3)), rec((7, 0.5, 0.1)), rec((9, 0.3, 0.6))];
    // sum over tokens of min(p, q): whole nucleus, then a 0.75 nucleus that drops token 11
    for (tk, nucleus, want) in [
        (&sorted, 1.0, 0.6),
        (&shuffled, 1.0, 0.6),
        (&sorted, 0.75, 0.475),
        (&shuffled, 0.75, 0.475),
    ] {
        let got = sweep_m3::leviathan(tk, 1.0, nucleus, 1.0, 1.0).unwrap();
        assert!(
            (got - want).abs() < 1e-6,
            "nucleus {nucleus}: got {got} want {want}"
        );
    }
}

#[test]
fn recurrence_counts_earlier_uses_inside_the_same_prompt() {
    // token 5 opens prompt 0; prompt 1 uses it again before rejecting it, so both rejects repeat
    // inside their own prompt although token 5 was first seen in prompt 0
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for i in 0..2 {
        let (r, s) = chain(i, i as u32, 0, 3);
        rounds.push(RoundRec { anchor_pos: 4, ..r });
        slots.extend(s.into_iter().map(|x| SlotRec { target_tok: 5, ..x }));
    }
    let t = make(rounds, slots, |t| {
        t.spans = Cow::Owned(vec![
            PromptSpan {
                prompt_id: 0,
                tok_offset: 0,
                prompt_len: 4,
                total_len: 7,
            },
            PromptSpan {
                prompt_id: 1,
                tok_offset: 7,
                prompt_len: 4,
                total_len: 7,
            },
        ]);
        t.prompt_toks = Cow::Owned(vec![5, 1, 2, 3, 5, 6, 6, 8, 9, 5, 10, 5, 6, 6]);
        t.hdr.flags |= F_HAS_PROMPT_TOKENS;
    });
    let s = sam_shift::shift(&t, &all(&t), 50);
    assert_eq!(num(&s, &["recurrence", "rejects"]), 2.0);
    assert_eq!(num(&s, &["recurrence", "r_repeat_pct"]), 100.0);
}

#[test]
fn disagreement_cells_follow_their_published_order() {
    let a = marked(&[0, 0, 0, 1, 3, 2, 1], |_, x| x.draft_rank_of_target = 0);
    let b = marked(&[0, 0, 0, 2, 0, 1, 1], |_, x| x.draft_rank_of_target = 0);
    let c = compare::run(&a, &b, &hw::builtin("gb10_ink_0069a").unwrap(), 20, false).unwrap();
    let J::A(order) = c.get("disagreement").unwrap().get("order").unwrap() else {
        panic!("order")
    };
    assert_eq!(
        order.iter().map(|n| n.str().unwrap()).collect::<Vec<_>>(),
        [
            "A_hit_B_hit",
            "A_hit_B_miss",
            "A_miss_B_hit",
            "A_miss_B_miss"
        ]
    );
    // over the slots both reached, round by round: neither x3; both then only B; only A;
    // both then only A; both then neither
    for (cell, want) in [3.0, 2.0, 1.0, 4.0].into_iter().enumerate() {
        assert_eq!(
            num(&c, &["disagreement", "counts", &cell.to_string()]),
            want,
            "cell {cell}"
        );
    }
}

#[test]
fn sharded_scan_keeps_the_mid_probe_samples() {
    // 40,000 slots scan in parallel shards; every shard's probe scores must survive the merge
    let mut t = passes::geometric(0.6, 8, 5_000);
    for x in t.slots.to_mut().iter_mut() {
        x.mid_reject_logit = if x.slot_flags & S_ACCEPTED != 0 {
            -1.0
        } else {
            1.0
        };
    }
    t.hdr.flags |= F_HAS_MIDPROBE;
    let rep = report(&t, &hw::builtin("m5u_ink_live").unwrap());
    assert_eq!(
        get(&rep, &["cascade_breaker", "m7", "mode"]).str(),
        Some("probe")
    );
    assert_eq!(
        num(&rep, &["cascade_breaker", "m7", "roc_auc"]),
        1.0,
        "every accept scores above every reject"
    );
}

#[test]
fn rank_beyond_the_shortlist_is_not_inside_it() {
    let t = marked(&[1, 0], |_, x| {
        if x.slot_flags & S_FIRST_REJECT != 0 {
            x.draft_rank_of_target = 1000;
        }
    });
    let r = report(&t, &hw::builtin("gb10_ink_0069a").unwrap());
    // three reached slots: one accepted, then two rejects whose target ranks 1000
    assert_eq!(num(&r, &["rank_waterfall", "in_u384_pct"]), 100.0 / 3.0);
    assert_eq!(num(&r, &["rank_waterfall", "gt_u384_pct"]), 200.0 / 3.0);
    assert_eq!(num(&r, &["rank_waterfall", "rejections", "8", "n"]), 2.0);
}

#[test]
fn pretty_printed_json_parses() {
    let j = json_out::parse("{\n  \"v_ms\": [10, 20,\n    30],\n  \"draft_ms\" : 1.5,\n  \"nested\": {\"k\": [ {\"n\": 1, \"median_ms\": 2.25} ]}\n}\n").unwrap();
    assert_eq!(
        (
            num(&j, &["v_ms", "2"]),
            num(&j, &["draft_ms"]),
            num(&j, &["nested", "k", "0", "median_ms"])
        ),
        (30.0, 1.5, 2.25)
    );
}

#[test]
fn oversized_round_is_rejected_not_a_panic() {
    let (r, s) = chain(0, 0, 0, 40);
    let t = make(vec![r], s, |t| t.hdr.max_k = 4);
    let packed = io::pack(&t);
    assert!(matches!(io::parse(&packed), Err(e) if e.contains("k_draft 40 exceeds")));
}

#[test]
fn parallel_shards_cover_small_selections_in_order() {
    // 9 rounds over 8 threads used to hand the seventh shard the bounds 14..9
    for n in 1..=64 {
        for threads in 1..=8 {
            let mut cover = vec![0u8; n];
            for (a, b) in passes::parallel(n, threads, |a, b| (a, b)) {
                assert!(a <= b && b <= n, "n {n}, {threads} threads: shard {a}..{b}");
                for c in &mut cover[a..b] {
                    *c += 1;
                }
            }
            assert!(
                cover.iter().all(|&c| c == 1),
                "n {n}, {threads} threads: every index in exactly one shard"
            );
        }
    }
}

#[test]
fn frontier_thresholds_are_quantiles() {
    let mut t = passes::geometric(0.6, 4, 96);
    for (i, x) in t.slots.to_mut().iter_mut().enumerate() {
        x.mid_reject_logit = ((i * 7) % 23) as f32;
    }
    t.hdr.flags |= F_HAS_MIDPROBE;
    let r = report(&t, &hw::builtin("m5u_ink_live").unwrap());
    let J::A(rows) = get(&r, &["cascade_breaker", "m7", "frontier"]) else {
        panic!("frontier")
    };
    let theta: Vec<f64> = rows.iter().map(|row| num(row, &["theta"])).collect();
    assert_eq!(theta.len(), 24);
    assert!(
        theta.windows(2).all(|w| w[0] <= w[1]),
        "thresholds must rise with the quantile: {theta:?}"
    );
}

#[test]
fn waterfall_prices_the_best_sweep_cell() {
    let (round, slots) = chain(0, 0, 1, 1);
    let trace = make(vec![round], slots, |t| {
        t.hdr.flags |= F_IS_SAMPLED;
        t.hdr.temp_target = 0.7;
        t.hdr.top_p_target = 0.95;
        t.hdr.topk_width = 1;
        t.topk = Some(Cow::Owned(vec![TopKRec {
            tok_id: 7,
            target_logp_t1: 0.0,
            draft_logp_t1: 0.0,
        }]));
    });
    let bytes = io::pack(&trace);
    let t = io::parse(&bytes).unwrap();
    let r = report(&t, &hw::builtin("gb10_ink_0069a").unwrap());
    let row = step_row(&r, "6_m3_ot_maxblock");
    assert_eq!(get(row, &["status"]).str(), Some("simulated"));
    assert_eq!(num(row, &["EL"]), num(&r, &["m3_sweep", "best", "EL"]));
}

#[test]
fn static_k_on_a_measured_trace_is_priced_by_the_curve_delta() {
    // k = 4 everywhere with no round accepting more, so the best static K is the drafted length
    // and the row must price as the measured baseline, not as the profile curve
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for (i, ka) in [2, 4, 1, 3, 0, 4, 2, 1].into_iter().enumerate() {
        let (mut r, s) = chain(i, 0, ka, 4);
        r.verify_us = 40_000;
        r.draft_us = 1_789;
        rounds.push(r);
        slots.extend(s);
    }
    let t = make(rounds, slots, |_| {});
    for name in ["gb10_ink_0069a", "gb10_ink_brief"] {
        let r = report(&t, &hw::builtin(name).unwrap());
        let row = step_row(&r, "2_static_k_star");
        assert_eq!(num(row, &["K"]), 4.0, "{name}");
        assert!((num(row, &["verify_ms"]) - 40.0).abs() < 1e-9, "{name}");
        assert!(num(row, &["gain_pct"]).abs() < 1e-9, "{name}");
    }
}

#[test]
fn recurrence_without_sequences_counts_repeated_misses() {
    // no prompt sequences, so each prompt's judged targets are its universe: token 5 is rejected
    // in every round of prompt 1, and all but its first reject repeat inside the prompt
    let (mut rounds, mut slots) = (Vec::new(), Vec::new());
    for pid in [0, 1, 1, 1] {
        let (r, s) = chain(rounds.len(), pid, 0, 3);
        rounds.push(r);
        slots.extend(s.into_iter().map(|x| SlotRec { target_tok: 5, ..x }));
    }
    let t = make(rounds, slots, |_| {});
    let s = sam_shift::shift(&t, &all(&t), 50);
    assert_eq!(num(&s, &["recurrence", "rejects"]), 4.0);
    assert_eq!(num(&s, &["recurrence", "r_repeat_pct"]), 50.0);
}

#[test]
fn compare_throughput_prices_only_the_joined_rounds() {
    // A carries 40 extra full-accept rounds that B lacks; they lift A's own trace, no joined round
    let (b, extra) = (passes::geometric(0.7, 4, 60), passes::geometric(1.0, 4, 40));
    let a = make(
        b.rounds
            .iter()
            .copied()
            .chain(extra.rounds.iter().copied().map(|mut r| {
                r.prompt_id = 900;
                r.slot_offset += b.slots.len() as u32;
                r
            }))
            .collect(),
        b.slots
            .iter()
            .copied()
            .chain(extra.slots.iter().copied().map(|mut x| {
                x.round_idx += b.rounds.len() as u32;
                x
            }))
            .collect(),
        |_| {},
    );
    let c = compare::run(&a, &b, &hw::builtin("m5u_ink_live").unwrap(), 50, false).unwrap();
    assert_eq!(num(&c, &["matched", "pct_of_a"]), 60.0);
    assert_eq!(num(&c, &["paired", "delta_EL"]), 0.0);
    assert_eq!(
        num(&c, &["paired", "delta_toks"]),
        0.0,
        "throughput must come from the joined rounds, like delta_EL"
    );
}
