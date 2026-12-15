// Zig 0.15.2 on Apple Silicon. The explicit target uses Zig's libSystem stubs.
// zig test -target aarch64-macos -mcpu=native compare.zig
// zig run -target aarch64-macos -mcpu=native -O ReleaseFast compare.zig
const std = @import("std");
const Row = [64]u32;

// Match the scalar Rust filter, including the write of one mask per job.
noinline fn filter(noalias rows: []const Row, noalias masks: []u64) void {
    for (rows, masks, 0..) |*row, *out, j| {
        const required: u32 = @intCast(2 + j % 8);
        var mask: u64 = 0;
        for (row, 0..) |x, c| {
            const clear = @intFromBool(x & 7 == 0);
            const enough = @intFromBool((x >> 8) & 15 >= required);
            mask |= @as(u64, clear & enough) << @intCast(c);
        }
        out.* = mask;
    }
}

fn benchmark(jobs: usize) !void {
    const allocator = std.heap.page_allocator;
    const rows = try allocator.alloc(Row, jobs);
    defer allocator.free(rows);
    const masks = try allocator.alloc(u64, jobs);
    defer allocator.free(masks);
    const expected = try allocator.alloc(u64, jobs);
    defer allocator.free(expected);
    for (rows, 0..) |*row, j| {
        expected[j] = 0;
        for (row, 0..) |*x, c| {
            x.* = @as(u32, @intCast(j * 64 + c + 1)) *% 2_654_435_761;
            if (x.* & 7 == 0 and (x.* >> 8) & 15 >= 2 + j % 8)
                expected[j] |= @as(u64, 1) << @intCast(c);
        }
    }

    const warmups = 5;
    var samples: [101]u64 = undefined;
    var timer = try std.time.Timer.start();
    for (0..warmups + samples.len) |trial| {
        std.mem.doNotOptimizeAway(rows.ptr);
        timer.reset();
        filter(rows, masks);
        std.mem.doNotOptimizeAway(masks.ptr);
        const ns = timer.read();
        if (!std.mem.eql(u64, masks, expected)) return error.MaskMismatch;
        if (trial >= warmups) samples[trial - warmups] = ns;
    }
    std.mem.sort(u64, &samples, {}, std.sort.asc(u64));
    var checksum: u64 = 0;
    for (masks, 1..) |mask, index| checksum +%= mask *% index;
    var buffer: [256]u8 = undefined;
    try std.fs.File.stdout().writeAll(try std.fmt.bufPrint(&buffer,
        \\{{"method":"zig","jobs":{d},"warmups":{d},"samples":{d},"checksum":"{x:0>16}","p50_ns":{d},"p95_ns":{d},"p99_ns":{d}}}
    ++ "\n", .{ jobs, warmups, samples.len, checksum, samples[50], samples[95], samples[99] }));
}

pub fn main() !void {
    for ([_]usize{ 100, 1_000, 10_000 }) |jobs| try benchmark(jobs);
}

test "exact disk threshold, each flag, mask endpoints and row-specific requirement" {
    var rows = [_]Row{@splat(2 << 8)} ** 2;
    rows[0][1] |= 1;
    rows[0][2] |= 2;
    rows[0][3] |= 4;
    rows[1][63] = 3 << 8;
    var masks: [2]u64 = undefined;
    filter(&rows, &masks);
    try std.testing.expectEqualSlices(u64, &.{ 0xffff_ffff_ffff_fff1, 1 << 63 }, &masks);
}
