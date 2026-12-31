// Reads all of a buffer once. Each group of 128 takes 128 KiB of it.

@group(0) @binding(0) var<storage, read_write> results: array<vec4<u32>>;
@group(0) @binding(1) var<storage, read> data: array<vec4<u32>>;

@compute @workgroup_size(128)
fn main(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(local_invocation_id) local: vec3<u32>,
) {
    let base = group.x * 8192u + local.x;
    var sum = vec4<u32>();
    for (var step = 0u; step < 64u; step++) {
        sum += data[base + step * 128u];
    }
    results[(group.x + local.x) & 1023u] = sum;
}
