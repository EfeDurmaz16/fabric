// swiftc -O metal.swift -o /tmp/fluid-metal && /tmp/fluid-metal
import Foundation
#if canImport(Metal)
import Metal
#endif

func fail(_ message: String, code: Int32 = 1) -> Never {
    FileHandle.standardError.write(Data("metal: \(message)\n".utf8))
    exit(code)
}

#if canImport(Metal)
// Two groups per job, each producing one 32-bit half of the little-endian mask.
// Each active lane owns a distinct bit, so summing the bits is equivalent to OR.
let source = """
    #include <metal_stdlib>
    using namespace metal;
    kernel void filter_candidates(device const uint *inputs [[buffer(0)]],
                                  device uint *words [[buffer(1)]],
                                  uint word [[threadgroup_position_in_grid]],
                                  uint lane [[thread_index_in_threadgroup]]) {
        uint x = inputs[word * 32 + lane];
        uint required = 2 + (word / 2) % 8;
        bool eligible = (x & 7) == 0 && ((x >> 8) & 15) >= required;
        uint mask = simd_sum(uint(eligible) << lane);
        if (lane == 0) words[word] = mask;
    }
    """

guard let device = MTLCreateSystemDefaultDevice() else {
    fail("no Metal device available", code: 77)
}
guard let queue = device.makeCommandQueue() else { fail("cannot create command queue") }
let pipeline: MTLComputePipelineState
do {
    let library = try device.makeLibrary(source: source, options: nil)
    guard let kernel = library.makeFunction(name: "filter_candidates") else {
        fail("missing filter_candidates kernel")
    }
    pipeline = try device.makeComputePipelineState(function: kernel)
} catch {
    fail("kernel compilation failed: \(error)")
}
guard pipeline.threadExecutionWidth >= 32 && pipeline.maxTotalThreadsPerThreadgroup >= 32 else {
    fail("requires at least 32 lanes per SIMD group", code: 77)
}

let warmups = 5
let samples = 101
for jobs in [100, 1_000, 10_000] {
    guard let input = device.makeBuffer(length: jobs * 64 * 4, options: .storageModeShared),
          let output = device.makeBuffer(length: jobs * 8, options: .storageModeShared) else {
        fail("cannot allocate shared buffers")
    }
    // Keep the shared allocation alive through the final CPU checksum.
    defer { withExtendedLifetime(output) {} }
    let lanes = input.contents().bindMemory(to: UInt32.self, capacity: jobs * 64)
    let masks = output.contents().bindMemory(to: UInt64.self, capacity: jobs)
    var expected = [UInt64](repeating: 0, count: jobs)
    for i in 0..<(jobs * 64) {
        let x = UInt32(i + 1) &* 2_654_435_761
        lanes[i] = x
        let job = i / 64
        if x & 7 == 0 && (x >> 8) & 15 >= UInt32(2 + job % 8) {
            expected[job] |= 1 << (i % 64)
        }
    }
    let groups = MTLSize(width: jobs * 2, height: 1, depth: 1)
    let threads = MTLSize(width: 32, height: 1, depth: 1)
    var wall = [UInt64]()
    var gpu = [UInt64]()
    for trial in -warmups..<samples {
        autoreleasepool {
            // Invalidate both words before each dispatch so a missing write cannot pass.
            memset(masks, 0xff, output.length)
            let start = DispatchTime.now().uptimeNanoseconds
            guard let command = queue.makeCommandBuffer(),
                  let encoder = command.makeComputeCommandEncoder() else {
                fail("cannot encode compute pass")
            }
            encoder.setComputePipelineState(pipeline)
            encoder.setBuffer(input, offset: 0, index: 0)
            encoder.setBuffer(output, offset: 0, index: 1)
            encoder.dispatchThreadgroups(groups, threadsPerThreadgroup: threads)
            encoder.endEncoding()
            command.commit()
            command.waitUntilCompleted()
            let elapsed = DispatchTime.now().uptimeNanoseconds - start
            guard command.status == .completed else {
                fail("compute failed: \(command.error?.localizedDescription ?? "unknown error")")
            }
            for job in 0..<jobs where masks[job] != expected[job] {
                fail("incorrect mask for job \(job) on trial \(trial)")
            }
            // One dispatch per command buffer. Metal's kernelStartTime measures CPU scheduling.
            let duration = command.gpuEndTime - command.gpuStartTime
            guard command.gpuStartTime > 0 && duration > 0 else {
                fail("GPU timestamps unavailable", code: 77)
            }
            if trial >= 0 {
                wall.append(elapsed)
                gpu.append(UInt64((duration * 1e9).rounded()))
            }
        }
    }
    var checksum: UInt64 = 0
    for job in 0..<jobs {
        checksum &+= masks[job] &* UInt64(job + 1)
    }
    wall.sort()
    gpu.sort()
    let result: [String: Any] = [
        "method": "metal", "device": device.name, "jobs": jobs,
        "samples": samples, "warmups": warmups,
        "checksum": String(format: "%016llx", checksum),
        "p50_ns": wall[50], "p95_ns": wall[95], "p99_ns": wall[99],
        "gpu_p50_ns": gpu[50], "gpu_p95_ns": gpu[95], "gpu_p99_ns": gpu[99],
    ]
    let data = try JSONSerialization.data(withJSONObject: result, options: .sortedKeys)
    print(String(decoding: data, as: UTF8.self))
}
#else
fail("Metal framework unavailable", code: 77)
#endif
