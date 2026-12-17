//! POSIX `mmap` with a plain-read fallback, the Mode A / Mode B reader, the Mode A packer and the
//! integrity checks. No count or offset from a file is used before it is bounds-checked.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::mem::size_of;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::slice;

use crate::format::*;

#[cfg(unix)]
mod sys {
    pub const PROT_READ: i32 = 1;
    pub const MAP_PRIVATE: i32 = 2;
    pub const WILLNEED: i32 = 3;
    #[cfg(target_os = "macos")]
    pub const SEQUENTIAL: i32 = 5;
    #[cfg(not(target_os = "macos"))]
    pub const SEQUENTIAL: i32 = 2;
    extern "C" {
        pub fn mmap(
            addr: *mut core::ffi::c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut core::ffi::c_void;
        pub fn munmap(addr: *mut core::ffi::c_void, len: usize) -> i32;
        pub fn madvise(addr: *mut core::ffi::c_void, len: usize, advice: i32) -> i32;
    }
}

/// File bytes: a read-only mapping for large files, a heap copy for stdin, small files and any
/// mapping failure. A file that shrinks while mapped can still raise SIGBUS on access.
pub struct Bytes {
    owned: Vec<u8>,
    mapped: Option<(*mut u8, usize)>,
}

impl Bytes {
    pub fn load(path: &str) -> Result<Bytes, String> {
        if path == "-" {
            let mut v = Vec::new();
            std::io::stdin()
                .read_to_end(&mut v)
                .map_err(|e| format!("stdin: {e}"))?;
            return Ok(Self::owned(v));
        }
        let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
        let len = file.metadata().map_err(|e| format!("{path}: {e}"))?.len() as usize;
        #[cfg(unix)]
        if len >= 64 * 1024 {
            // SAFETY: a read-only private mapping of an open file; `Drop` unmaps it exactly once and
            // nothing writes through it.
            let p = unsafe {
                sys::mmap(
                    std::ptr::null_mut(),
                    len,
                    sys::PROT_READ,
                    sys::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            if p as isize != -1 && !p.is_null() {
                let b = Bytes {
                    owned: Vec::new(),
                    mapped: Some((p as *mut u8, len)),
                };
                let streaming = b.get(7).is_some_and(|f| f & (F_STREAMING >> 8) as u8 != 0);
                // SAFETY: `[p, p + len)` is the mapping created just above.
                unsafe {
                    sys::madvise(
                        p,
                        len,
                        if streaming {
                            sys::SEQUENTIAL
                        } else {
                            sys::WILLNEED
                        },
                    )
                };
                return Ok(b);
            }
        }
        Ok(Self::owned(
            std::fs::read(path).map_err(|e| format!("{path}: {e}"))?,
        ))
    }

    fn owned(v: Vec<u8>) -> Bytes {
        Bytes {
            owned: v,
            mapped: None,
        }
    }
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self.mapped {
            // SAFETY: pointer and length come from one `mmap` that lives until `Drop`.
            Some((p, n)) => unsafe { slice::from_raw_parts(p, n) },
            None => &self.owned,
        }
    }
}

impl Drop for Bytes {
    fn drop(&mut self) {
        if let Some((p, n)) = self.mapped {
            // SAFETY: the same mapping, released once here.
            unsafe { sys::munmap(p as *mut core::ffi::c_void, n) };
        }
    }
}

/// Raw bytes of a slice of plain-data records.
fn as_bytes<T>(items: &[T]) -> &[u8] {
    // SAFETY: `T` is a `#[repr(C)]` record of integers and floats, so its bytes are plain data.
    unsafe { slice::from_raw_parts(items.as_ptr() as *const u8, size_of_val(items)) }
}

/// Bounds- and alignment-checked view of `[off, off + count * size_of::<T>())` as `&[T]`.
fn sect<'a, T: Copy>(bytes: &'a [u8], off: u64, count: u64, what: &str) -> Result<&'a [T], String> {
    let bad =
        || format!("{what} section: offset {off} x count {count} leaves the file or is misaligned");
    let end = count
        .checked_mul(size_of::<T>() as u64)
        .and_then(|n| off.checked_add(n))
        .ok_or_else(bad)?;
    if (count > 0 && off < HEADER_BYTES as u64)
        || !(bytes.as_ptr() as usize + off as usize).is_multiple_of(std::mem::align_of::<T>())
        || end > bytes.len() as u64
    {
        return Err(bad());
    }
    // SAFETY: the range lies inside `bytes`, is aligned for `T`, and every bit pattern is a valid `T`.
    Ok(unsafe {
        slice::from_raw_parts(bytes.as_ptr().add(off as usize) as *const T, count as usize)
    })
}

fn sections<'a>(bytes: &'a [u8], t: &mut Trace<'a>) -> Result<(), String> {
    let h = t.hdr;
    t.rounds = Cow::Borrowed(sect(bytes, h.rounds_offset, h.n_rounds, "rounds")?);
    t.slots = Cow::Borrowed(sect(bytes, h.slots_offset, h.n_slots, "slots")?);
    if h.has(F_HAS_TOPK) && h.topk_width > 0 {
        let n = h
            .n_slots
            .checked_mul(h.topk_width as u64)
            .ok_or("topk count overflows u64")?;
        let tk = sect::<TopKRec>(bytes, h.topk_offset, n, "topk")?;
        if !tk.is_empty() {
            t.topk = Some(Cow::Borrowed(tk));
        }
    }
    if h.has(F_HAS_PROMPT_TOKENS) {
        t.spans = Cow::Borrowed(sect(
            bytes,
            h.prompt_spans_offset,
            h.n_prompts as u64,
            "prompt spans",
        )?);
        t.prompt_toks = Cow::Borrowed(sect(
            bytes,
            h.prompt_tokens_offset,
            h.n_prompt_tokens,
            "prompt tokens",
        )?);
    }
    if h.has(F_HAS_CUSTOM_V) {
        t.custom_v = Some(Cow::Borrowed(sect(
            bytes,
            h.custom_v_offset,
            CUSTOM_V_LEN as u64,
            "custom V",
        )?));
    }
    Ok(())
}

/// Mode B: `[RoundRec][SlotRec x k][TopKRec x k x width]` frames back to back. Reading stops at the
/// first incomplete frame and reports how many bytes were left over.
fn stream(bytes: &[u8], t: &mut Trace<'_>) -> Result<(), String> {
    let h = t.hdr;
    if h.rounds_offset != HEADER_BYTES as u64 {
        return Err(format!(
            "streaming header puts the first round at {}, expected {HEADER_BYTES}",
            h.rounds_offset
        ));
    }
    let (tkw, has_tk) = (h.topk_width as usize, h.has(F_HAS_TOPK) && h.topk_width > 0);
    let mut pos = HEADER_BYTES;
    let mut rounds = Vec::with_capacity(bytes.len() / 72);
    let mut slots = Vec::new();
    let mut topk = Vec::new();
    while bytes.len() - pos >= 32 {
        // SAFETY: 32 bytes remain, and `RoundRec` is plain data with no alignment requirement here.
        let mut r: RoundRec =
            unsafe { (bytes.as_ptr().add(pos) as *const RoundRec).read_unaligned() };
        if r.k_draft as usize > MAX_K {
            return Err(format!(
                "round {}: k_draft {} exceeds {MAX_K}",
                rounds.len(),
                r.k_draft
            ));
        }
        let k = r.k_draft as usize;
        let frame = 32 + k * (64 + if has_tk { 12 * tkw } else { 0 });
        if bytes.len() - pos < frame {
            break;
        }
        r.slot_offset = slots.len() as u32;
        for j in 0..k {
            // SAFETY: slot `j` lies inside the complete frame checked just above.
            unsafe {
                slots.push(
                    (bytes.as_ptr().add(pos + 32 + j * 64) as *const SlotRec).read_unaligned(),
                )
            };
        }
        if has_tk {
            for j in 0..k * tkw {
                // SAFETY: the top-k block lies inside the complete frame checked just above.
                unsafe {
                    topk.push(
                        (bytes.as_ptr().add(pos + 32 + k * 64 + j * 12) as *const TopKRec)
                            .read_unaligned(),
                    )
                };
            }
        }
        rounds.push(r);
        pos += frame;
    }
    t.truncated_tail_bytes = (bytes.len() - pos) as u64;
    t.rounds = Cow::Owned(rounds);
    t.slots = Cow::Owned(slots);
    if has_tk && !topk.is_empty() {
        t.topk = Some(Cow::Owned(topk));
    }
    Ok(())
}

/// Invariants every later pass relies on. Anything else is reported by `validate`, not rejected.
fn check(t: &Trace) -> Result<(), String> {
    let mut n = 0u64;
    for (i, r) in t.rounds.iter().enumerate() {
        let k = r.k_draft as usize;
        if r.k_accepted as usize > k {
            return Err(format!(
                "round {i}: k_accepted {} exceeds k_draft {k}",
                r.k_accepted
            ));
        }
        if k > MAX_K {
            return Err(format!("round {i}: k_draft {k} exceeds {MAX_K}"));
        }
        let a = r.slot_offset as u64;
        if a + k as u64 > t.slots.len() as u64 {
            return Err(format!(
                "round {i}: slots start at {a} and leave the slot section"
            ));
        }
        n += k as u64;
        let s = t.slots_of(r);
        let mut acc = 0u64;
        for (j, x) in s.iter().enumerate() {
            if x.parent_slot >= 0 {
                if x.parent_slot as usize >= j {
                    return Err(format!(
                        "round {i} slot {j}: parent_slot {} is not an earlier slot",
                        x.parent_slot
                    ));
                }
                if x.slot_flags & S_ACCEPTED != 0
                    && s[x.parent_slot as usize].slot_flags & S_ACCEPTED == 0
                {
                    return Err(format!(
                        "round {i} slot {j}: an accepted slot hangs off a rejected parent"
                    ));
                }
            }
            acc += (x.slot_flags & S_ACCEPTED != 0) as u64;
        }
        if acc != r.k_accepted as u64 {
            return Err(format!(
                "round {i}: {acc} slots are flagged accepted but k_accepted is {}",
                r.k_accepted
            ));
        }
    }
    if !t.streaming && (t.rounds.len() as u64 != t.hdr.n_rounds || n != t.hdr.n_slots) {
        return Err(format!(
            "header counts {} rounds / {} slots, sections hold {} / {n}",
            t.hdr.n_rounds,
            t.hdr.n_slots,
            t.rounds.len()
        ));
    }
    for sp in t.spans.iter() {
        if sp.tok_offset as u64 + sp.total_len as u64 > t.prompt_toks.len() as u64
            || sp.prompt_len > sp.total_len
        {
            return Err(format!(
                "prompt span {}: token range leaves the prompt-token section",
                sp.prompt_id
            ));
        }
    }
    Ok(())
}

/// Parses either mode. Returns `Err` on any structural problem.
pub fn parse(bytes: &[u8]) -> Result<Trace<'_>, String> {
    let hdr = Header::from_bytes(bytes)?;
    let mut t = Trace {
        hdr,
        rounds: Cow::Borrowed(&[]),
        slots: Cow::Borrowed(&[]),
        topk: None,
        spans: Cow::Borrowed(&[]),
        prompt_toks: Cow::Borrowed(&[]),
        custom_v: None,
        truncated_tail_bytes: 0,
        streaming: hdr.has(F_STREAMING),
    };
    if t.streaming {
        stream(bytes, &mut t)?;
    } else {
        sections(bytes, &mut t)?;
    }
    check(&t)?;
    Ok(t)
}

/// Human-readable findings that do not stop a profile: flag drift, duplicate keys, out-of-vocab ids.
pub fn validate(t: &Trace) -> Vec<String> {
    let mut w = Vec::new();
    if t.truncated_tail_bytes > 0 {
        w.push(format!(
            "{} bytes after the last complete frame were ignored",
            t.truncated_tail_bytes
        ));
    }
    let mut keys = HashSet::new();
    for (i, r) in t.rounds.iter().enumerate() {
        if r.k_draft == 0 {
            w.push(format!("round {i}: k_draft is 0"));
        }
        if !keys.insert((r.prompt_id, r.anchor_pos)) {
            w.push(format!("round {i}: repeats (prompt_id, anchor_pos)"));
        }
        let ka = r.k_accepted as usize;
        for (j, x) in t.slots_of(r).iter().enumerate() {
            if x.slot_idx as usize != j || x.round_idx as usize != i {
                w.push(format!(
                    "round {i} slot {j}: slot_idx {} round_idx {}",
                    x.slot_idx, x.round_idx
                ));
            }
            if j == 0 || x.parent_slot as usize == j - 1 {
                let want = if j < ka {
                    S_ACCEPTED
                } else if j == ka {
                    S_FIRST_REJECT
                } else {
                    S_AFTER_REJECT
                };
                if x.slot_flags & 0b111 != want {
                    w.push(format!(
                        "round {i} slot {j}: slot_flags {:03b} disagree with k_accepted {ka}",
                        x.slot_flags & 0b111
                    ));
                }
            }
            if t.hdr.vocab_size > 0
                && (x.draft_tok >= t.hdr.vocab_size || x.target_tok >= t.hdr.vocab_size)
            {
                w.push(format!(
                    "round {i} slot {j}: token id outside vocab_size {}",
                    t.hdr.vocab_size
                ));
            }
        }
        if w.len() >= 40 {
            w.push("... more findings omitted".into());
            return w;
        }
    }
    if !t.slots.is_empty()
        && t.slots
            .iter()
            .all(|x| x.p_target_tok == 0.0 && x.entropy_target == 0.0 && x.tvd_exact == 0.0)
    {
        w.push("p_target_tok, entropy_target and tvd_exact are exactly 0.0 on every slot: a reached token has non-zero probability, so the writer zero-filled fields it should have left NaN".into());
    }
    w
}

/// Writes the canonical sectioned layout: `Header | RoundRec[] | SlotRec[] | TopKRec[] | PromptSpan[]
/// | u32[] | f32[33]`, every section 64-byte aligned. Byte-identical to `dprf_emit.py` output.
pub fn pack(t: &Trace) -> Vec<u8> {
    let mut h = t.hdr;
    let mut out = vec![0u8; HEADER_BYTES];
    let section = |out: &mut Vec<u8>, bytes: &[u8]| -> u64 {
        if bytes.is_empty() {
            return 0;
        }
        while !out.len().is_multiple_of(64) {
            out.push(0);
        }
        let off = out.len() as u64;
        out.extend_from_slice(bytes);
        off
    };
    let tk = t.topk.as_deref().unwrap_or(&[]);
    h.rounds_offset = section(&mut out, as_bytes(&t.rounds));
    h.slots_offset = section(&mut out, as_bytes(&t.slots));
    h.topk_offset = section(&mut out, as_bytes(tk));
    h.prompt_spans_offset = section(&mut out, as_bytes(&t.spans));
    h.prompt_tokens_offset = section(&mut out, as_bytes(&t.prompt_toks));
    h.custom_v_offset = section(&mut out, as_bytes(t.custom_v.as_deref().unwrap_or(&[])));
    h.flags &= !(F_STREAMING | F_HAS_TOPK | F_HAS_PROMPT_TOKENS | F_HAS_CUSTOM_V);
    h.flags |= (F_HAS_TOPK * u16::from(!tk.is_empty()))
        | (F_HAS_PROMPT_TOKENS * u16::from(!t.spans.is_empty()))
        | (F_HAS_CUSTOM_V * u16::from(t.custom_v.is_some()));
    h.n_rounds = t.rounds.len() as u64;
    h.n_slots = t.slots.len() as u64;
    h.n_prompt_tokens = t.prompt_toks.len() as u64;
    h.n_prompts = match (
        t.spans.len() as u32,
        t.rounds.iter().map(|r| r.prompt_id + 1).max(),
    ) {
        (0, Some(m)) if h.n_prompts == 0 => m,
        (n, _) => n.max(h.n_prompts),
    };
    if h.max_k == 0 {
        h.max_k = t.rounds.iter().map(|r| r.k_draft).max().unwrap_or(0);
    }
    out[..HEADER_BYTES].copy_from_slice(as_bytes(std::slice::from_ref(&h)));
    out
}

/// FNV-1a 64 of the file bytes, a cheap identity for receipts.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &x| {
        (h ^ x as u64).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
