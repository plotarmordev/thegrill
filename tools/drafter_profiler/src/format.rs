//! DPRF v1 wire format: little-endian, `#[repr(C)]`, no padding. Readers validate every offset
//! before casting, so a truncated or hostile file can only produce an error, never a bad pointer.

use std::borrow::Cow;
use std::mem::{offset_of, size_of};

pub const HEADER_BYTES: usize = 192;
pub const VERSION: u16 = 1;
pub const BOM: u32 = 0x0102_0304;
pub const MAX_K: usize = 32;
/// Widest DPRF v1 top-k table accepted by the reader and the sampled-mode sweep.
pub const MAX_TOPK: usize = 128;
pub const CUSTOM_V_LEN: usize = 33;

// Header.flags
pub const F_HAS_TOPK: u16 = 1;
pub const F_HAS_MIDPROBE: u16 = 1 << 1;
pub const F_HAS_GUMBEL: u16 = 1 << 2;
pub const F_HAS_VOCAB_CLASS: u16 = 1 << 3;
pub const F_IS_TREE: u16 = 1 << 4;
pub const F_IS_SAMPLED: u16 = 1 << 5;
pub const F_HAS_PROMPT_TOKENS: u16 = 1 << 6;
pub const F_STREAMING: u16 = 1 << 7;
pub const F_HAS_CUSTOM_V: u16 = 1 << 8;
/// The trace was built from a k1 / E[L] summary, not from per-slot capture.
pub const F_FROM_SUMMARY: u16 = 1 << 9;

// SlotRec.slot_flags
pub const S_ACCEPTED: u8 = 1;
pub const S_FIRST_REJECT: u8 = 1 << 1;
pub const S_AFTER_REJECT: u8 = 1 << 2;
pub const S_IN_PROMPT_COPY: u8 = 1 << 3;
pub const S_RECYCLABLE: u8 = 1 << 4;
pub const S_IN_TOP128: u8 = 1 << 5;
pub const S_IN_U384: u8 = 1 << 6;
pub const S_HAS_TF_CHECK: u8 = 1 << 7;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Header {
    pub magic: [u8; 4],
    pub version: u16,
    pub flags: u16,
    pub endian_bom: u32,
    pub header_bytes: u32,
    pub vocab_size: u32,
    pub n_prompts: u32,
    pub hw_profile_id: u16,
    pub max_k: u16,
    pub topk_width: u16,
    pub reserved0: u16,
    pub temp_target: f32,
    pub top_p_target: f32,
    pub temp_draft: f32,
    pub top_p_draft: f32,
    pub n_rounds: u64,
    pub n_slots: u64,
    pub n_prompt_tokens: u64,
    pub rounds_offset: u64,
    pub slots_offset: u64,
    pub topk_offset: u64,
    pub prompt_spans_offset: u64,
    pub prompt_tokens_offset: u64,
    pub custom_v_offset: u64,
    pub reserved1: u64,
    pub model_id: [u8; 32],
    pub drafter_id: [u8; 32],
}

/// One verify round. `k_accepted` draft tokens are committed plus one target token.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RoundRec {
    pub prompt_id: u32,
    pub anchor_pos: u32,
    pub slot_offset: u32,
    pub k_draft: u16,
    pub k_accepted: u16,
    pub verify_us: u32,
    pub draft_us: u32,
    pub round_flags: u16,
    pub shed_rows_post: u16,
    pub prompt_len: u32,
}

/// One draft slot. Unknown optionals are `NaN` or `0`; they are never read as zero-valued data.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SlotRec {
    pub round_idx: u32,
    pub draft_tok: u32,
    pub target_tok: u32,
    pub target_rank_of_draft: u32,
    pub draft_rank_of_target: u32,
    pub p_target_tok: f32,
    pub p_draft_tok: f32,
    pub q_draft_tok: f32,
    pub q_target_tok: f32,
    pub entropy_target: f32,
    pub entropy_draft: f32,
    pub tvd_exact: f32,
    pub mid_reject_logit: f32,
    pub gumbel_margin: f32,
    pub slot_idx: u16,
    pub parent_slot: i16,
    pub slot_flags: u8,
    pub tok_class_pair: u8,
    pub reserved: u16,
}

/// `T = 1` log-probabilities of one token inside a slot's top-k list.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TopKRec {
    pub tok_id: u32,
    pub target_logp_t1: f32,
    pub draft_logp_t1: f32,
}

/// Range of one prompt's tokens inside the packed `u32` prompt-token section.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PromptSpan {
    pub prompt_id: u32,
    pub tok_offset: u32,
    pub prompt_len: u32,
    pub total_len: u32,
}

const _: () = {
    assert!(
        size_of::<Header>() == HEADER_BYTES
            && size_of::<RoundRec>() == 32
            && size_of::<SlotRec>() == 64
            && size_of::<TopKRec>() == 12
            && size_of::<PromptSpan>() == 16
    );
    assert!(
        offset_of!(Header, n_rounds) == 48
            && offset_of!(Header, model_id) == 128
            && offset_of!(RoundRec, k_draft) == 12
            && offset_of!(SlotRec, slot_idx) == 56
            && offset_of!(SlotRec, slot_flags) == 60
    );
};

impl Header {
    pub fn from_bytes(b: &[u8]) -> Result<Header, String> {
        if b.len() < HEADER_BYTES {
            return Err(format!(
                "file is {} bytes, shorter than the {HEADER_BYTES}-byte header",
                b.len()
            ));
        }
        // SAFETY: `Header` is `#[repr(C)]` over integers and floats only, so every bit pattern is a
        // valid value, and `read_unaligned` has no alignment requirement.
        let h: Header = unsafe { (b.as_ptr() as *const Header).read_unaligned() };
        if h.magic != *b"DPRF" {
            return Err("bad magic: not a DPRF file".into());
        }
        if h.endian_bom != BOM {
            return Err("endian BOM mismatch: file was written on a byte-incompatible host".into());
        }
        if h.version != VERSION {
            return Err(format!("unsupported DPRF version {}", h.version));
        }
        if h.header_bytes as usize != HEADER_BYTES {
            return Err(format!(
                "header_bytes is {}, expected {HEADER_BYTES}",
                h.header_bytes
            ));
        }
        if h.max_k as usize > MAX_K || h.topk_width as usize > MAX_TOPK {
            return Err(format!(
                "max_k {} or topk_width {} out of range",
                h.max_k, h.topk_width
            ));
        }
        Ok(h)
    }

    pub fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    /// NUL-padded UTF-8 name field.
    pub fn id(&self, field: &[u8; 32]) -> String {
        let end = field.iter().position(|&c| c == 0).unwrap_or(field.len());
        String::from_utf8_lossy(&field[..end]).into_owned()
    }
}

/// A parsed trace. Sectioned files lend their slices; live streams are packed into owned vectors.
pub struct Trace<'a> {
    pub hdr: Header,
    pub rounds: Cow<'a, [RoundRec]>,
    pub slots: Cow<'a, [SlotRec]>,
    pub topk: Option<Cow<'a, [TopKRec]>>,
    pub spans: Cow<'a, [PromptSpan]>,
    pub prompt_toks: Cow<'a, [u32]>,
    pub custom_v: Option<Cow<'a, [f32]>>,
    pub truncated_tail_bytes: u64,
    pub streaming: bool,
}

impl Trace<'_> {
    pub fn slots_of(&self, r: &RoundRec) -> &[SlotRec] {
        let a = r.slot_offset as usize;
        &self.slots[a..a + r.k_draft as usize]
    }

    /// The `topk_width` records of one slot, indexed by slot position.
    pub fn topk_of(&self, slot_pos: usize) -> &[TopKRec] {
        match &self.topk {
            Some(tk) => {
                let w = self.hdr.topk_width as usize;
                &tk[slot_pos * w..slot_pos * w + w]
            }
            None => &[],
        }
    }

    /// Prompt plus generated tokens of one prompt when the file carries them.
    pub fn prompt_seq(&self, prompt_id: u32) -> Option<&[u32]> {
        let s = self.spans.iter().find(|s| s.prompt_id == prompt_id)?;
        let a = s.tok_offset as usize;
        Some(&self.prompt_toks[a..a + s.total_len as usize])
    }
}

/// Generated tokens before this round's first target: `anchor_pos - prompt_len` when known.
pub fn gen_pos(r: &RoundRec) -> Option<u32> {
    (r.prompt_len > 0).then(|| r.anchor_pos.saturating_sub(r.prompt_len))
}

/// Generated position of slot `j`'s target token inside the prompt's sequence.
pub fn target_pos(r: &RoundRec, j: usize) -> usize {
    r.anchor_pos as usize + 1 + j
}
