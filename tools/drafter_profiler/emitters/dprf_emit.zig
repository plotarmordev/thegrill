//! Append-only DPRF v1 emitter for TensorFold (Zig 0.17.0).
//! `zig run emitters/dprf_emit.zig -- OUT.dprf [TOPK_WIDTH]` writes the cross-language parity
//! fixture: three prompts, six rounds of three slots, the same bytes NumPy writes sectioned.
const std = @import("std");

pub const FLAG_HAS_TOPK: u16 = 1 << 0;
pub const FLAG_IS_SAMPLED: u16 = 1 << 5;
pub const FLAG_STREAMING: u16 = 1 << 7;

pub const Header = extern struct {
    magic: [4]u8 = "DPRF".*,
    version: u16 = 1,
    flags: u16 = FLAG_STREAMING,
    endian_bom: u32 = 0x01020304,
    header_bytes: u32 = 192,
    vocab_size: u32 = 0,
    n_prompts: u32 = 0,
    hw_profile_id: u16 = 0,
    max_k: u16 = 16,
    topk_width: u16 = 0,
    reserved0: u16 = 0,
    temp_target: f32 = 0,
    top_p_target: f32 = 1,
    temp_draft: f32 = 0,
    top_p_draft: f32 = 1,
    n_rounds: u64 = 0,
    n_slots: u64 = 0,
    n_prompt_tokens: u64 = 0,
    rounds_offset: u64 = 192,
    slots_offset: u64 = 0,
    topk_offset: u64 = 0,
    prompt_spans_offset: u64 = 0,
    prompt_tokens_offset: u64 = 0,
    custom_v_offset: u64 = 0,
    reserved1: u64 = 0,
    model_id: [32]u8 = @splat(0),
    drafter_id: [32]u8 = @splat(0),
};

pub const RoundRec = extern struct {
    prompt_id: u32,
    anchor_pos: u32,
    slot_offset: u32 = 0,
    k_draft: u16,
    k_accepted: u16,
    verify_us: u32 = 0,
    draft_us: u32 = 0,
    round_flags: u16 = 0,
    shed_rows_post: u16 = 0,
    prompt_len: u32 = 0,
};

pub const SlotRec = extern struct {
    round_idx: u32,
    draft_tok: u32,
    target_tok: u32,
    target_rank_of_draft: u32 = 0,
    draft_rank_of_target: u32 = 0,
    p_target_tok: f32 = std.math.nan(f32),
    p_draft_tok: f32 = std.math.nan(f32),
    q_draft_tok: f32 = std.math.nan(f32),
    q_target_tok: f32 = std.math.nan(f32),
    entropy_target: f32 = std.math.nan(f32),
    entropy_draft: f32 = std.math.nan(f32),
    tvd_exact: f32 = std.math.nan(f32),
    mid_reject_logit: f32 = std.math.nan(f32),
    gumbel_margin: f32 = std.math.nan(f32),
    slot_idx: u16,
    parent_slot: i16,
    slot_flags: u8,
    tok_class_pair: u8 = 0,
    reserved: u16 = 0,
};

pub const TopKRec = extern struct { tok_id: u32, target_logp_t1: f32, draft_logp_t1: f32 };

comptime {
    std.debug.assert(@sizeOf(Header) == 192 and @sizeOf(RoundRec) == 32 and @sizeOf(SlotRec) == 64 and @sizeOf(TopKRec) == 12);
}

/// Crash-safe live stream: every round is one streaming write with no buffer and no allocation, so
/// a `SIGKILL` leaves each finished frame readable and `drafter-deep-profiler pack` recovers it.
pub const Writer = struct {
    io: std.Io,
    file: std.Io.File,

    pub fn open(io: std.Io, path: []const u8, hdr: Header) !Writer {
        const file = try std.Io.Dir.cwd().createFile(io, path, .{});
        errdefer file.close(io);
        try file.writeStreamingAll(io, std.mem.asBytes(&hdr));
        return .{ .io = io, .file = file };
    }

    /// Appends `[RoundRec][SlotRec x k][TopKRec x k x topk_width]`; pass an empty `topk` without HAS_TOPK.
    pub fn round(w: Writer, r: RoundRec, slots: []const SlotRec, topk: []const TopKRec) !void {
        const pieces = [_][]const u8{ std.mem.asBytes(&r), std.mem.sliceAsBytes(slots), std.mem.sliceAsBytes(topk) };
        var i: usize = 0;
        var off: usize = 0;
        while (i < pieces.len) {
            if (pieces[i].len == off) {
                i += 1;
                off = 0;
                continue;
            }
            off += try w.file.writeStreaming(w.io, &.{}, &.{pieces[i][off..]}, 1);
        }
    }

    pub fn close(w: Writer) void {
        w.file.close(w.io);
    }
};

fn ff(x: f64) f32 {
    return @floatCast(x);
}

/// The synthetic trace that `tests/cross_lang_parity.py` also writes with NumPy.
fn demo(io: std.Io, path: []const u8, topk_width: u16) !void {
    var hdr = Header{ .flags = FLAG_HAS_TOPK | FLAG_IS_SAMPLED | FLAG_STREAMING, .vocab_size = 2000, .n_prompts = 3, .hw_profile_id = 1, .max_k = 3, .topk_width = topk_width, .temp_target = 0.7, .top_p_target = 0.95 };
    @memcpy(hdr.model_id[0.."synth-model".len], "synth-model");
    @memcpy(hdr.drafter_id[0.."synth-drafter".len], "synth-drafter");
    const w = try Writer.open(io, path, hdr);
    defer w.close();
    const ka = [_]u16{ 1, 2, 3, 0, 2, 1 };
    for (0..6) |i| {
        var slots: [3]SlotRec = undefined;
        var topk: [12]TopKRec = undefined;
        for (0..3) |j| {
            const fi: f64 = @floatFromInt(i);
            const fj: f64 = @floatFromInt(j);
            const draft: u32 = @intCast((i * 7 + j * 13) % 2000);
            const target: u32 = if (j < ka[i]) draft else draft + 1 + @as(u32, @intCast(j));
            const cls = struct {
                fn of(tok: u32) u8 {
                    return @intCast(tok % 7 + 1);
                }
            }.of;
            slots[j] = .{
                .round_idx = @intCast(i),
                .draft_tok = draft,
                .target_tok = target,
                .target_rank_of_draft = if (j < ka[i]) 1 else @intCast(2 + j),
                .draft_rank_of_target = if (j < ka[i]) 1 else @intCast(5 + j),
                .p_target_tok = ff(0.5 - 0.05 * fj),
                .p_draft_tok = ff(0.3 + 0.01 * fi),
                .q_draft_tok = 0.25,
                .q_target_tok = 0.2,
                .entropy_target = ff(0.4 + 0.1 * fj),
                .entropy_draft = 0.6,
                .tvd_exact = 0.1,
                .slot_idx = @intCast(j),
                .parent_slot = @as(i16, @intCast(j)) - 1,
                .slot_flags = @as(u8, @intFromBool(j < ka[i])) | (@as(u8, @intFromBool(j == ka[i])) << 1) | (@as(u8, @intFromBool(j > ka[i])) << 2),
                .tok_class_pair = (@as(u8, cls(target)) << 4) | cls(draft),
            };
            for (0..4) |c| {
                const fc: f64 = @floatFromInt(c + 1);
                topk[j * 4 + c] = .{ .tok_id = (draft + 3 * @as(u32, @intCast(c))) % 2000, .target_logp_t1 = ff(-0.1 * fc), .draft_logp_t1 = ff(-0.2 * fc) };
            }
        }
        try w.round(.{ .prompt_id = @intCast(i % 3), .anchor_pos = 40 + 7 * @as(u32, @intCast(i)), .k_draft = 3, .k_accepted = ka[i], .prompt_len = 40 }, &slots, if (topk_width > 0) &topk else &.{});
    }
}

pub fn main(init: std.process.Init) !void {
    var args = std.process.Args.Iterator.init(init.minimal.args);
    _ = args.next();
    const path = args.next() orelse return error.UsageZigRunOutDprfTopkWidth;
    const width = if (args.next()) |w| try std.fmt.parseInt(u16, w, 10) else 4;
    try demo(init.io, path, width);
}
