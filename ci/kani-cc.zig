// Native cc/gcc entry point for the Linux Kani fallback. All paths come from
// the authenticated installation. No host shell or driver lookup is needed.
const std = @import("std");

pub fn main() !void {
    var arena = std.heap.ArenaAllocator.init(std.heap.page_allocator);
    defer arena.deinit();
    const allocator = arena.allocator();
    const args = try std.process.argsAlloc(allocator);
    const bin = try std.fs.selfExeDirPathAlloc(allocator);

    const driver = try allocator.alloc([]const u8, args.len + 3);
    driver[0] = try std.fs.path.join(allocator, &.{ bin, "..", "zig" });
    driver[1] = "cc";
    driver[2] = "-target";
    driver[3] = "x86_64-linux-gnu.2.39";
    @memcpy(driver[4..], args[1..]);
    return std.process.execv(allocator, driver);
}
