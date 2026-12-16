//! Command line: hand-written parser, dispatch and exit codes (0 ok, 1 usage or I/O, 2 corrupt trace).

use std::io::Write;
use std::time::Instant;

use crate::compare;
use crate::format::*;
use crate::hw::{self, Hw};
use crate::io;
use crate::json_out::{self, J};
use crate::passes::{self, Band};
use crate::render;
use crate::sam_shift::Sam;
use crate::sweep_m3;

const USAGE: &str = "\
drafter-deep-profiler 1.0.0 - exact drafter autopsy over DPRF v1 traces

USAGE:
  drafter-deep-profiler profile  TRACE.dprf [--hw NAME] [--band BAND] [--curve FILE]
                                [--draft-ms X] [--views LIST] [--bootstrap N] [--json] [--no-color]
  drafter-deep-profiler compare  A.dprf B.dprf [MORE.dprf ...] [--hw NAME] [--curve FILE]
                                [--bootstrap N] [--allow-partial] [--json] [--no-color]
  drafter-deep-profiler whatif   TRACE.dprf [--hw all|NAME] [--curve FILE] [--band BAND] [--json]
  drafter-deep-profiler pack     STREAM.dprf -o SECTIONED.dprf
  drafter-deep-profiler validate TRACE.dprf [--json]
  drafter-deep-profiler schema   [--json]
  drafter-deep-profiler selftest

  --hw        gb10_ink_0069a, gb10_ink_brief, m5u_ink_live, m5u_ink_opt, gb10_q4_p678, m5u_q4;
              default is the trace header's hw_profile_id, else its embedded V curve
  --curve     TensorFold profile.json, or {\"v_ms\": [V(1), V(2), ...], \"draft_ms\": ...}
  --band      all (default), body_48_255, prefix_0_47, tail_256p, by anchor_pos - prompt_len
  --views     comma list of waterfall,optree,entropy,survival,class,shift,copy,m3,whatif,vwrf,cbm
  TRACE       a .dprf file, or - for stdin; output is plain text; --timing adds an elapsed_ms key
  exit codes  0 ok, 1 usage or I/O error, 2 corrupt or truncated trace";

const VIEWS: [&str; 11] = [
    "waterfall",
    "optree",
    "entropy",
    "survival",
    "class",
    "shift",
    "copy",
    "m3",
    "whatif",
    "vwrf",
    "cbm",
];

/// `pricing_model.py` reference rows: `[E, V x5, dec tok/s x5, wall@256 x5]`, five configs.
const PM_GOLDEN: [[f64; 16]; 5] = [
    [
        1.35,
        31.092,
        29.8428571429,
        15.972,
        11.095,
        27.965,
        71.4676722827,
        74.2898432913,
        142.038586142,
        201.409005982,
        78.9783229709,
        69.3008356649,
        71.9512961895,
        133.728448736,
        185.098762004,
        76.3405274806,
    ],
    [
        2.05078125,
        35.6075804234,
        30.4561683382,
        17.2346429157,
        11.8820827007,
        29.8138243198,
        78.9180599662,
        91.0513317788,
        167.527377486,
        237.265642243,
        92.8309870546,
        76.2842212639,
        87.5632532919,
        156.08723988,
        214.952747731,
        89.2079354961,
    ],
    [
        3.31516260428,
        41.7193353148,
        31.9299340439,
        19.4842322856,
        13.6950820231,
        32.6603276407,
        96.4943368211,
        123.53766826,
        211.069926422,
        294.448205577,
        121.007374014,
        92.5857131386,
        117.203106425,
        193.226768962,
        260.845769273,
        114.923253523,
    ],
    [
        4.25856476821,
        45.0168199852,
        32.707247396,
        20.7305380036,
        14.6926341582,
        34.3150511756,
        109.287454363,
        146.857554004,
        242.078746384,
        335.268563817,
        140.546774706,
        104.300506971,
        137.991570762,
        218.89563024,
        292.381976481,
        132.405278227,
    ],
    [
        5.09408453372,
        45.9598087465,
        32.9093276273,
        21.0631531212,
        14.951970455,
        34.8828328318,
        123.964773035,
        168.767599237,
        275.910820208,
        381.453167486,
        160.021828225,
        117.587465278,
        157.16331618,
        246.192661789,
        326.898467963,
        149.551775727,
    ],
];

struct Fail(String, i32);

impl Fail {
    fn usage(msg: impl Into<String>) -> Fail {
        Fail(msg.into(), 1)
    }
    fn io(msg: impl Into<String>) -> Fail {
        Fail(msg.into(), 1)
    }
    fn corrupt(msg: String) -> Fail {
        Fail(msg, 2)
    }
}

struct Flags {
    paths: Vec<String>,
    band: Band,
    hw: Option<String>,
    curve: Option<String>,
    draft_ms: Option<f64>,
    views: Vec<String>,
    bootstrap: usize,
    allow_partial: bool,
    timing: bool,
    json: bool,
    out: Option<String>,
}

fn value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, Fail> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| Fail::usage(format!("{flag} needs a value")))
}

fn number(args: &[String], i: &mut usize, flag: &str) -> Result<f64, Fail> {
    let x: f64 = value(args, i, flag)?
        .parse()
        .map_err(|e| Fail::usage(format!("{flag}: {e}")))?;
    if !x.is_finite() || x < 0.0 {
        return Err(Fail::usage(format!(
            "{flag} must be a finite non-negative number"
        )));
    }
    Ok(x)
}

fn parse_flags(args: &[String]) -> Result<Flags, Fail> {
    let mut f = Flags {
        paths: Vec::new(),
        band: Band::All,
        hw: None,
        curve: None,
        draft_ms: None,
        views: Vec::new(),
        bootstrap: 1000,
        allow_partial: false,
        timing: false,
        json: false,
        out: None,
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--json" => f.json = true,
            "--no-color" => {}
            "--allow-partial" => f.allow_partial = true,
            "--timing" => f.timing = true,
            "--band" => f.band = Band::parse(value(args, &mut i, a)?).map_err(Fail::usage)?,
            "--hw" => f.hw = Some(value(args, &mut i, a)?.to_string()),
            "--curve" => f.curve = Some(value(args, &mut i, a)?.to_string()),
            "--out" | "-o" => f.out = Some(value(args, &mut i, a)?.to_string()),
            "--views" => {
                f.views = value(args, &mut i, a)?
                    .split(',')
                    .filter(|v| !v.is_empty())
                    .map(str::to_string)
                    .collect()
            }
            "--bootstrap" => f.bootstrap = number(args, &mut i, a)? as usize,
            "--draft-ms" => f.draft_ms = Some(number(args, &mut i, a)?),
            _ if a.starts_with('-') && a != "-" => {
                return Err(Fail::usage(format!("unknown flag {a}")))
            }
            _ => f.paths.push(a.to_string()),
        }
        i += 1;
    }
    if let Some(bad) = f.views.iter().find(|v| !VIEWS.contains(&v.as_str())) {
        return Err(Fail::usage(format!(
            "unknown view {bad:?}: expected any of {}",
            VIEWS.join(",")
        )));
    }
    Ok(f)
}

impl Flags {
    fn one_trace(&self, cmd: &str) -> Result<&str, Fail> {
        match self.paths.as_slice() {
            [p] => Ok(p),
            _ => Err(Fail::usage(format!("{cmd} takes exactly one TRACE.dprf"))),
        }
    }

    /// The profile named on the command line, else the trace header's, else the embedded curve.
    fn hw_for(&self, t: &Trace, name: Option<&str>) -> Result<Hw, Fail> {
        let unknown = |n: &str| {
            Fail::usage(format!(
                "unknown --hw {n:?}: expected one of {} or all",
                hw::NAMES.join(", ")
            ))
        };
        let mut p = match name {
            Some(n) => hw::builtin(n).ok_or_else(|| unknown(n))?,
            None if (1..=hw::NAMES.len()).contains(&(t.hdr.hw_profile_id as usize)) => {
                hw::builtin(hw::NAMES[t.hdr.hw_profile_id as usize - 1]).expect("built-in id")
            }
            None => {
                let base = hw::builtin("gb10_ink_0069a").expect("built-in");
                Hw::from_custom_v(t.custom_v.as_deref().unwrap_or(&[]), &base).ok_or_else(|| {
                    Fail::usage(
                        "trace declares a custom hardware profile: pass --hw NAME or --curve FILE",
                    )
                })?
            }
        };
        if let Some(path) = &self.curve {
            let text =
                std::fs::read_to_string(path).map_err(|e| Fail::io(format!("{path}: {e}")))?;
            let j = json_out::parse(&text).map_err(|e| Fail::io(format!("{path}: {e}")))?;
            let label = name.unwrap_or("curve");
            p = hw::from_json(&j, &p, label).map_err(Fail::io)?;
        }
        if let Some(d) = self.draft_ms {
            p.draft_ms = d;
            p.source.push_str("; draft_ms from --draft-ms");
        }
        Ok(p)
    }
}

fn emit(f: &Flags, rep: &J, start: Instant) -> i32 {
    let mut rep = rep.clone();
    if f.timing {
        if let J::O(o) = &mut rep {
            o.push((
                "timing".into(),
                J::o(vec![(
                    "elapsed_ms",
                    J::f(start.elapsed().as_secs_f64() * 1000.0),
                )]),
            ));
        }
    }
    let text = if f.json {
        json_out::to_text(&rep)
    } else {
        render::text(&rep)
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
    0
}

fn cmd_profile(f: Flags, start: Instant) -> Result<i32, Fail> {
    let path = f.one_trace("profile")?;
    if f.hw.as_deref() == Some("all") {
        return Err(Fail::usage("profile takes one --hw; use whatif for all"));
    }
    let bytes = io::Bytes::load(path).map_err(Fail::io)?;
    let t = io::parse(&bytes).map_err(Fail::corrupt)?;
    let sel = passes::select(&t, f.band).map_err(Fail::usage)?;
    let hw = f.hw_for(&t, f.hw.as_deref())?;
    let rep = passes::report(&t, &sel, &hw, &f.views, f.bootstrap);
    Ok(emit(&f, &rep, start))
}

fn cmd_whatif(f: Flags, start: Instant) -> Result<i32, Fail> {
    let path = f.one_trace("whatif")?;
    let bytes = io::Bytes::load(path).map_err(Fail::io)?;
    let t = io::parse(&bytes).map_err(Fail::corrupt)?;
    let sel = passes::select(&t, f.band).map_err(Fail::usage)?;
    let every = f.hw.as_deref() == Some("all") || (f.hw.is_none() && f.curve.is_none());
    let names: Vec<Option<&str>> = if every {
        hw::NAMES.iter().copied().map(Some).collect()
    } else {
        vec![f.hw.as_deref()]
    };
    let mut reps = Vec::new();
    for name in names {
        let hw = f.hw_for(&t, name)?;
        let rep = passes::report(&t, &sel, &hw, &["whatif".to_string()], f.bootstrap);
        reps.push(rep.get("whatif_hw").cloned().unwrap_or(J::N));
    }
    let body = if reps.len() == 1 {
        reps.pop().unwrap_or(J::N)
    } else {
        J::A(reps)
    };
    let rep = J::o(vec![
        ("schema_version", J::s("dprf-whatif-v1")),
        ("whatif_hw", body),
    ]);
    Ok(emit(&f, &rep, start))
}

fn cmd_compare(f: Flags, start: Instant) -> Result<i32, Fail> {
    if f.paths.len() < 2 {
        return Err(Fail::usage("compare needs A.dprf B.dprf [MORE.dprf ...]"));
    }
    let files: Vec<io::Bytes> = f
        .paths
        .iter()
        .map(|p| io::Bytes::load(p).map_err(Fail::io))
        .collect::<Result<_, _>>()?;
    let traces: Vec<Trace<'_>> = files
        .iter()
        .map(|b| io::parse(b).map_err(Fail::corrupt))
        .collect::<Result<_, _>>()?;
    let hw = f.hw_for(&traces[0], f.hw.as_deref())?;
    let mut pairs = Vec::new();
    for b in &traces[1..] {
        pairs.push(
            compare::run(&traces[0], b, &hw, f.bootstrap, f.allow_partial).map_err(Fail::usage)?,
        );
    }
    let rep = J::o(vec![
        ("schema_version", J::s("dprf-compare-v1")),
        ("hw", J::s(hw.name)),
        ("pairs", J::A(pairs)),
    ]);
    Ok(emit(&f, &rep, start))
}

fn cmd_pack(f: Flags) -> Result<i32, Fail> {
    let path = f.one_trace("pack")?;
    let Some(dest) = f.out.clone() else {
        return Err(Fail::usage("pack needs -o OUT.dprf"));
    };
    if f.json {
        return Err(Fail::usage(
            "pack prints one summary line and takes no --json",
        ));
    }
    let bytes = io::Bytes::load(path).map_err(Fail::io)?;
    let t = io::parse(&bytes).map_err(Fail::corrupt)?;
    let same = |p: &str| std::fs::canonicalize(p).ok();
    if same(path).is_some() && same(path) == same(&dest) {
        return Err(Fail::usage("pack refuses to overwrite its input"));
    }
    let out = io::pack(&t);
    std::fs::write(&dest, &out).map_err(|e| Fail::io(format!("{dest}: {e}")))?;
    println!(
        "packed {} rounds, {} slots, {} bytes -> {}",
        t.rounds.len(),
        t.slots.len(),
        out.len(),
        dest
    );
    Ok(0)
}

fn cmd_validate(f: Flags) -> Result<i32, Fail> {
    let path = f.one_trace("validate")?;
    let bytes = io::Bytes::load(path).map_err(Fail::io)?;
    let rep = match io::parse(&bytes) {
        Ok(t) => {
            let warnings = io::validate(&t);
            J::o(vec![
                ("schema_version", J::s("dprf-validate-v1")),
                ("valid", J::B(true)),
                ("file_bytes", J::U(bytes.len() as u64)),
                ("fnv1a64", J::s(format!("{:016x}", io::fnv1a64(&bytes)))),
                (
                    "header",
                    passes::header_json(
                        &t.hdr,
                        t.rounds.len() as u64,
                        t.slots.len() as u64,
                        t.streaming,
                        t.truncated_tail_bytes,
                    ),
                ),
                (
                    "warnings",
                    J::A(warnings.iter().map(|w| J::s(w.clone())).collect()),
                ),
            ])
        }
        Err(e) => J::o(vec![
            ("schema_version", J::s("dprf-validate-v1")),
            ("valid", J::B(false)),
            ("file_bytes", J::U(bytes.len() as u64)),
            ("error", J::s(e)),
        ]),
    };
    let code = if matches!(rep.get("valid"), Some(J::B(false))) {
        2
    } else {
        0
    };
    emit(&f, &rep, Instant::now());
    Ok(code)
}

const SCHEMA: &str = "\
DPRF v1 wire format (little-endian, version 1, 64-byte-aligned sections)
Header 192 B   magic 'DPRF' | version u16 | flags u16 | endian_bom 0x01020304 | header_bytes 192
               vocab_size n_prompts u32 | hw_profile_id max_k topk_width reserved0 u16
               temp_target top_p_target temp_draft top_p_draft f32 | n_rounds n_slots n_prompt_tokens u64
               rounds_offset slots_offset topk_offset prompt_spans_offset prompt_tokens_offset
               custom_v_offset reserved1 u64 | model_id drafter_id [u8; 32]
RoundRec 32 B  prompt_id anchor_pos slot_offset u32 | k_draft k_accepted u16 | verify_us draft_us u32
               round_flags shed_rows_post u16 | prompt_len u32
SlotRec 64 B   round_idx draft_tok target_tok target_rank_of_draft draft_rank_of_target u32
               p_target_tok p_draft_tok q_draft_tok q_target_tok entropy_target entropy_draft
               tvd_exact mid_reject_logit gumbel_margin f32 (NaN = unknown) | slot_idx u16
               parent_slot i16 | slot_flags tok_class_pair u8 | reserved u16
TopKRec 12 B   tok_id u32 | target_logp_t1 draft_logp_t1 f32     PromptSpan 16 B  prompt_id tok_offset
               prompt_len total_len u32     CustomV 132 B  f32[33], V(0) = draft ms
flags          0 HAS_TOPK 1 HAS_MIDPROBE 2 HAS_GUMBEL 3 HAS_VOCAB_CLASS 4 IS_TREE 5 IS_SAMPLED
               6 HAS_PROMPT_TOKENS 7 STREAMING 8 HAS_CUSTOM_V 9 FROM_SUMMARY
slot_flags     0 accepted 1 first_reject 2 after_reject 3 in_prompt_copy 4 recyclable_match
               5 in_top128 6 in_u384 7 has_tf_check
tok_class      0 Unknown 1 WordStart 2 Subword 3 Punct 4 Whitespace 5 Numeric 6 Code 7 Special
sectioned      Header | RoundRec[] | SlotRec[] | TopKRec[] | PromptSpan[] | u32[] | f32[33]
streaming      Header | [RoundRec | SlotRec x k_draft | TopKRec x k_draft x topk_width]*
hw_profile_id  0 custom 1 gb10_ink_0069a 2 gb10_ink_brief 3 m5u_ink_live 4 m5u_ink_opt
               5 gb10_q4_p678 6 m5u_q4
whatif status  measured exact lower_bound upper_bound oracle if_fixed simulated limit
opt_tree       invalid_dynamic_k missing_ranks independence_upper_bound exact lower_bound";

fn checks() -> Vec<(&'static str, Result<(), String>)> {
    let pricing = || {
        let (c, mut worst) = (hw::PmCurves::reference(), 0.0f64);
        for ((mode, p, k, d), gold) in [
            (0u8, 0.55, 7usize, 1.79),
            (1, 0.75, 10, 3.05),
            (2, 0.78, 12, 3.00),
            (2, 0.82, 15, 3.10),
            (2, 0.85, 15, 3.20),
        ]
        .iter()
        .zip(PM_GOLDEN)
        {
            let r = hw::pm_row(*mode, *p, *k, *d, &c);
            for (x, g) in std::iter::once(r.el)
                .chain(r.v)
                .chain(r.dec)
                .chain(r.wall)
                .zip(gold)
            {
                worst = worst.max((x - g).abs());
            }
        }
        (worst <= 0.05)
            .then_some(())
            .ok_or_else(|| format!("worst pricing_model.py deviation {worst:.4}"))
    };
    let geometric = || {
        let t = passes::geometric(0.6, 7, 200_000);
        let sel: Vec<u32> = (0..t.rounds.len() as u32).collect();
        let a = passes::scan(&t, &sel);
        let (s, pi) = (passes::survival(&a), passes::rank_pi(&a, 16));
        let pow = |j: usize| 0.6f64.powi(j as i32);
        let ge: f64 = (1..=7).map(pow).sum();
        let w = (0..7)
            .map(|j| (s.w[j] * s.acc[j] - (j + 1..=7).map(pow).sum::<f64>()).abs())
            .fold(0.0, f64::max);
        // with no mass on alternative ranks the best tree of every budget is the chain itself
        let mut chain_pi = pi;
        for d in chain_pi.iter_mut() {
            d[2..].fill(0.0);
        }
        let opt = hw::opt_tree(&chain_pi, 7).el;
        let dev = (s.el - ge).abs().max(w).max((opt[6] - ge).abs());
        (dev < 0.01)
            .then_some(())
            .ok_or_else(|| format!("geometric chain deviates by {dev:.4}"))
    };
    let tree = || {
        let mut pi = [[0.0; 17]; 32];
        pi[0][1..=2].copy_from_slice(&[0.6, 0.4]);
        pi[1][1..=2].copy_from_slice(&[0.6, 0.4]);
        pi[2][1..=2].copy_from_slice(&[0.6, 0.4]);
        let got = hw::opt_tree(&pi, 3).el;
        let want = [0.6, 1.0, 1.36, 1.6, 1.84, 2.056];
        (got[..6].iter().zip(want).all(|(x, y)| (x - y).abs() < 1e-9))
            .then_some(())
            .ok_or_else(|| format!("OPT-Tree gave {got:?}"))
    };
    let tvd = || {
        let (l, m) = ((0.7f64).ln(), (0.3f64).ln());
        let tk = |(a, b): (f64, f64), (c, d): (f64, f64)| {
            [
                TopKRec {
                    tok_id: 7,
                    target_logp_t1: a as f32,
                    draft_logp_t1: c as f32,
                },
                TopKRec {
                    tok_id: 9,
                    target_logp_t1: b as f32,
                    draft_logp_t1: d as f32,
                },
            ]
        };
        let (same, half) = (
            sweep_m3::leviathan(&tk((l, m), (l, m)), 1.0, 1.0, 1.0, 1.0),
            sweep_m3::leviathan(
                &tk((l, m), ((0.5f64).ln(), (0.5f64).ln())),
                1.0,
                1.0,
                1.0,
                1.0,
            ),
        );
        (same == Some(1.0) && half.is_some_and(|x| (x - 0.8).abs() < 1e-6))
            .then_some(())
            .ok_or_else(|| format!("1 - TVD mismatch: {same:?} {half:?}"))
    };
    let auc = || {
        let perfect = vec![(10.0f32, true), (9.0, true), (-10.0, false), (-9.0, false)];
        let ties = vec![(1.0f32, true), (1.0, false)];
        (passes::auc(&perfect) == Some(1.0) && passes::auc(&ties) == Some(0.5))
            .then_some(())
            .ok_or_else(|| "ROC-AUC mismatch".into())
    };
    let sam = || {
        let mut psam = Sam::new(4);
        [1u32, 2, 3, 4].into_iter().for_each(|c| psam.extend(c));
        let (mut st, mut l, mut got) = (0u32, 0u32, Vec::new());
        for c in [1u32, 2, 3, 4, 5, 2, 3] {
            psam.walk(&mut st, &mut l, c);
            got.push(l);
        }
        let mut csam = Sam::new(6);
        [1u32, 2, 3, 4, 1, 2]
            .into_iter()
            .for_each(|c| csam.extend(c));
        (got == [1, 2, 3, 4, 0, 1, 2] && csam.repeated_len() == 2)
            .then_some(())
            .ok_or_else(|| {
                format!(
                    "suffix automaton gave {got:?} and repeated length {}",
                    csam.repeated_len()
                )
            })
    };
    let conserved = || {
        let t = passes::geometric(0.5, 7, 20_000);
        let sel: Vec<u32> = (0..t.rounds.len() as u32).collect();
        let a = passes::scan(&t, &sel);
        let (reached, acc, rej) = (
            a.depth.iter().sum::<u64>(),
            a.acc.iter().sum::<u64>(),
            a.rej_rank.iter().sum::<u64>(),
        );
        let ok = a.k_acc == acc
            && reached == acc + rej
            && a.k_draft == reached + a.after.iter().sum::<u64>()
            && a.rank[0][passes::RANK_KS.len()] == reached
            && a.pi.iter().map(|r| r[1]).sum::<u64>() == acc
            && rej > 0;
        ok.then_some(()).ok_or_else(|| {
            format!(
                "reached {reached}, accepted {acc}, first rejects {rej}, drafted {}",
                a.k_draft
            )
        })
    };
    vec![
        ("pricing_model.py parity (<= 0.05 tok/s)", pricing()),
        ("geometric chain E[L], weights, rank-1 tree", geometric()),
        ("OPT-Tree best-first optimum", tree()),
        ("Leviathan acceptance equals 1 - TVD", tvd()),
        ("ROC-AUC perfect probe and ties", auc()),
        ("suffix automaton walk and repeat length", sam()),
        ("rank, entropy and class counts conserved", conserved()),
    ]
}

fn cmd_selftest(f: Flags) -> Result<i32, Fail> {
    let results = checks();
    let rep = J::A(
        results
            .iter()
            .map(|(name, r)| {
                J::o(vec![
                    ("check", J::s(*name)),
                    ("ok", J::B(r.is_ok())),
                    (
                        "detail",
                        J::s(r.as_ref().err().cloned().unwrap_or_default()),
                    ),
                ])
            })
            .collect(),
    );
    if f.json {
        let rep = J::o(vec![
            ("schema_version", J::s("dprf-selftest-v1")),
            (
                "passed",
                J::U(results.iter().filter(|(_, r)| r.is_ok()).count() as u64),
            ),
            ("checks", rep),
        ]);
        Ok(emit(&f, &rep, Instant::now()))
    } else {
        for (name, r) in &results {
            println!(
                "{}  {name}{}",
                if r.is_ok() { "ok  " } else { "FAIL" },
                r.as_ref()
                    .err()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            );
        }
        Ok(i32::from(results.iter().any(|(_, r)| r.is_err())))
    }
}

fn dispatch(args: &[String], start: Instant) -> Result<(i32, String), Fail> {
    let cmd = match args.first().map(String::as_str) {
        None => return Err(Fail::usage(USAGE)),
        Some("help" | "--help" | "-h") => return Ok((0, USAGE.to_string())),
        Some(
            cmd @ ("profile" | "whatif" | "compare" | "pack" | "validate" | "schema" | "selftest"),
        ) => cmd,
        Some(other) => return Err(Fail::usage(format!("unknown command {other:?}\n\n{USAGE}"))),
    };
    let f = parse_flags(&args[1..])?;
    let code = match cmd {
        "profile" => cmd_profile(f, start)?,
        "whatif" => cmd_whatif(f, start)?,
        "compare" => cmd_compare(f, start)?,
        "pack" => cmd_pack(f)?,
        "validate" => cmd_validate(f)?,
        "schema" => emit(
            &f,
            &J::o(vec![
                ("schema_version", J::s("dprf-schema-v1")),
                ("text", J::s(SCHEMA)),
            ]),
            start,
        ),
        _ => cmd_selftest(f)?,
    };
    Ok((code, String::new()))
}

pub fn run(args: &[String]) -> i32 {
    match dispatch(args, Instant::now()) {
        Ok((code, text)) => {
            if !text.is_empty() {
                println!("{text}");
            }
            code
        }
        Err(Fail(msg, code)) => {
            eprintln!("error: {msg}");
            code
        }
    }
}
