// Chains of multiply and add that never leave the registers.
// Each invocation does 512 rounds of 16 steps on 4 numbers: 65536 operations.

@group(0) @binding(0) var<storage, read_write> results: array<vec4<f32>>;

@compute @workgroup_size(128)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let factor = vec4<f32>(0.999) - f32(id.x & 7u) * 0.0001;
    var a = vec4<f32>(0.1, 0.2, 0.3, 0.4) + f32(id.x);
    var b = a.wzyx;
    for (var round = 0u; round < 512u; round++) {
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
        a = fma(a, factor, b); b = fma(b, factor, -a);
    }
    results[id.x & 1023u] = a + b;
}
