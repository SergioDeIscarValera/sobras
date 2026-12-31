//! Does a kernel with the processor: machine code made on the spot, that each
//! thread runs.

use std::time::Instant;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{F32, F64, I32, I64};
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module as _, default_libcall_names};

use super::source::{Kernel, Kind};
use super::translate::Translator;
use crate::Result;
use crate::join::{Join, Number};

/// Seconds of a batch: as those of a card, for all to end together.
const BATCH: f64 = 0.03;
const GROWTH: f64 = 8.0;
/// Numbers of the first batch.
const FIRST: u64 = 256;

/// Joins the values of the function, from a number and for as many as it is
/// told, which is one at least. It leaves two words: of a whole number the low
/// and the high half, and of a float itself and what the sum lost by rounding.
type Code = extern "C" fn(first: u64, count: u64, to: &mut [u64; 2]);

/// A kernel as machine code. It stays in memory until the program ends.
#[derive(Clone, Copy)]
pub struct Processor {
    code: Code,
    float: bool,
}

impl Processor {
    pub fn new(kernel: &Kernel) -> Result<Self> {
        let mut flags = settings::builder();
        for (name, value) in
            [("opt_level", "speed"), ("use_colocated_libcalls", "false"), ("is_pic", "false")]
        {
            flags.set(name, value)?;
        }
        let isa = cranelift_native::builder()?.finish(settings::Flags::new(flags))?;
        let fused = isa.has_native_fma();
        let mut module = JITModule::new(JITBuilder::with_isa(isa, default_libcall_names()));
        let mut context = module.make_context();
        let empty = module.make_signature();
        context.func.signature = empty.clone();
        context.func.signature.params = vec![AbiParam::new(I64); 3];
        let mut kept = FunctionBuilderContext::new();
        let to = FunctionBuilder::new(&mut context.func, &mut kept);
        let mut translator = Translator::new(to, &kernel.module, &kernel.info, empty, fused);
        write(&mut translator, kernel)?;
        translator.to.finalize(module.target_config());
        let name = module.declare_function("batch", Linkage::Local, &context.func.signature)?;
        module.define_function(name, &mut context).map_err(|error| format!("{error:?}"))?;
        module.finalize_definitions()?;
        let code = module.get_finalized_function(name);
        // SAFETY: it was made with these three arguments and no result, as C
        // does here, and its memory is never freed: the module does not do it
        // when it is dropped.
        let code = unsafe { std::mem::transmute::<*const u8, Code>(code) };
        Ok(Self { code, float: matches!(kernel.kind, Kind::F32 | Kind::F64) })
    }

    fn batch(self, first: u64, count: u64) -> Number {
        let mut to = [0; 2];
        (self.code)(first, count, &mut to);
        if self.float {
            Number::Real(f64::from_bits(to[0]), f64::from_bits(to[1]))
        } else {
            Number::Whole((u128::from(to[1]) << 64 | u128::from(to[0])).cast_signed())
        }
    }
}

/// The loop that goes around the function of the kernel.
fn write(on: &mut Translator, kernel: &Kernel) -> Result<()> {
    let (entry, body) = (on.to.create_block(), on.to.create_block());
    let end = on.to.create_block();
    on.to.append_block_params_for_function_params(entry);
    on.to.switch_to_block(entry);
    on.to.seal_block(entry);
    let [first, count, to] = *on.to.block_params(entry) else { unreachable!("it has three") };
    let (n, left) = (on.to.declare_var(I64), on.to.declare_var(I64));
    on.to.def_var(n, first);
    on.to.def_var(left, count);
    let kind = match kernel.kind {
        Kind::U32 | Kind::I32 => I32,
        Kind::U64 | Kind::I64 => I64,
        Kind::F32 => F32,
        Kind::F64 => F64,
    };
    let float = matches!(kernel.kind, Kind::F32 | Kind::F64);
    let signed = matches!(kernel.kind, Kind::I32 | Kind::I64);
    let wide = if float { F64 } else { I64 };
    let totals = [on.to.declare_var(wide), on.to.declare_var(wide)];
    let (least, most) = match kernel.kind {
        Kind::I32 | Kind::I64 => (i64::MIN as u64, i64::MAX as u64),
        Kind::U32 | Kind::U64 => (0, u64::MAX),
        Kind::F32 | Kind::F64 => (f64::NEG_INFINITY.to_bits(), f64::INFINITY.to_bits()),
    };
    let start = match kernel.join {
        Join::Sum => 0,
        Join::Min => most,
        Join::Max => least,
    };
    for (total, bits) in totals.into_iter().zip([start, 0]) {
        let bits = on.number(wide, bits);
        on.to.def_var(total, bits);
    }
    on.to.ins().jump(body, &[]);

    on.to.switch_to_block(body);
    let number = on.to.use_var(n);
    let value = on.value(kernel.value, number)?;
    let value = match kind {
        F32 => on.to.ins().fpromote(F64, value),
        I32 if signed => on.to.ins().sextend(I64, value),
        I32 => on.to.ins().uextend(I64, value),
        _ => value,
    };
    join(on, totals, value, kernel.join, float, signed);
    let one = on.number(I64, 1);
    let next = on.to.ins().iadd(number, one);
    on.to.def_var(n, next);
    let rest = on.to.use_var(left);
    let rest = on.to.ins().isub(rest, one);
    on.to.def_var(left, rest);
    on.to.ins().brif(rest, body, &[], end, &[]);
    on.to.seal_block(body);

    on.to.switch_to_block(end);
    on.to.seal_block(end);
    let mut words = totals.map(|total| on.to.use_var(total));
    if kernel.join != Join::Sum && signed {
        let sign = on.number(I32, 63);
        words[1] = on.to.ins().sshr(words[0], sign);
    }
    for (at, word) in words.into_iter().enumerate() {
        on.to.ins().store(MemFlagsData::trusted(), word, to, at as i32 * 8);
    }
    on.to.ins().return_(&[]);
    Ok(())
}

fn join(
    on: &mut Translator,
    totals: [Variable; 2],
    value: Value,
    join: Join,
    float: bool,
    signed: bool,
) {
    let [total, other] = totals.map(|total| on.to.use_var(total));
    let (new, rest) = match (join, float, signed) {
        (Join::Sum, true, _) => {
            // What each addition rounds is exact, and it is kept.
            let sum = on.to.ins().fadd(total, value);
            let part = on.to.ins().fsub(sum, total);
            let back = on.to.ins().fsub(sum, part);
            let (one, two) = (on.to.ins().fsub(total, back), on.to.ins().fsub(value, part));
            let lost = on.to.ins().fadd(one, two);
            (sum, on.to.ins().fadd(other, lost))
        }
        (Join::Sum, false, _) => {
            // In 128 bits, which no batch can fill.
            let sum = on.to.ins().iadd(total, value);
            let carry = on.to.ins().icmp(IntCC::UnsignedLessThan, sum, value);
            let carry = on.to.ins().uextend(I64, carry);
            let high = on.to.ins().iadd(other, carry);
            if signed {
                let sign = on.number(I32, 63);
                let sign = on.to.ins().sshr(value, sign);
                (sum, on.to.ins().iadd(high, sign))
            } else {
                (sum, high)
            }
        }
        (Join::Min, true, _) => (on.to.ins().fmin(total, value), other),
        (Join::Max, true, _) => (on.to.ins().fmax(total, value), other),
        (Join::Min, _, true) => (on.to.ins().smin(total, value), other),
        (Join::Max, _, true) => (on.to.ins().smax(total, value), other),
        (Join::Min, ..) => (on.to.ins().umin(total, value), other),
        (Join::Max, ..) => (on.to.ins().umax(total, value), other),
    };
    on.to.def_var(totals[0], new);
    on.to.def_var(totals[1], rest);
}

/// One thread, which learns how much it does.
pub struct Hand {
    processor: Processor,
    join: Join,
    most: u64,
    /// Numbers a second.
    pub speed: f64,
}

impl Hand {
    pub fn new(processor: Processor, join: Join) -> Self {
        Self { processor, join, most: FIRST, speed: 0.0 }
    }

    /// Does batches until `next` gives no more, as a card does.
    pub fn run(
        &mut self,
        mut next: impl FnMut(u64, f64) -> Option<(u64, u64)>,
    ) -> Result<Option<Number>> {
        let mut total: Option<Number> = None;
        while let Some((first, count)) = next(self.most, self.speed) {
            let start = Instant::now();
            let number = self.processor.batch(first, count);
            let took = start.elapsed().as_secs_f64().max(1e-7);
            self.speed = count as f64 / took;
            if count == self.most {
                self.most = (count as f64 * (BATCH / took).clamp(0.25, GROWTH)).max(1.0) as u64;
            }
            total = Some(match total {
                Some(total) => total.join(number, self.join)?,
                None => number,
            });
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::source::compile;

    fn of(text: &str, join: Join, first: u64, count: u64) -> Number {
        let kernel = compile(text, "test.wgsl", join).unwrap_or_else(|error| panic!("{error}"));
        Processor::new(&kernel)
            .unwrap_or_else(|error| panic!("{error}: {text}"))
            .batch(first, count)
    }

    /// What some lines leave in `r`, which can use `a` and `b`, both from `n`.
    fn check<T: Into<i128>>(kind: &str, lines: &str, same: impl Fn(u32, u32) -> T) {
        let text = format!(
            "struct Pair {{ v: u32, w: vec3<u32>, t: array<u32, 2> }}
            const TABLE = array<u32, 5>(3u, 1u, 4u, 1u, 5u);
            fn bump(x: ptr<function, u32>) {{ *x += 5u; }}
            fn deep(a: u32, b: u32) -> u32 {{
                var x = a;
                loop {{
                    if x < 10u {{ return x; }}
                    if (x & 63u) == 7u {{ break; }}
                    x = x / 2u + (b & 1u);
                    continuing {{ x -= 1u; break if x == 77u; }}
                }}
                return x + 1000u;
            }}
            fn value(n: u64) -> {kind} {{
                let h = n * 11400714819323198485lu;
                let a = u32(h >> 32u);
                let b = u32(h);
                {lines}
            }}"
        );
        let same = |n: u64| {
            let h = n.wrapping_mul(11400714819323198485);
            same((h >> 32) as u32, h as u32).into()
        };
        let expected = (0..2000).map(same).sum();
        assert_eq!(of(&text, Join::Sum, 0, 2000), Number::Whole(expected), "{lines}");
    }

    #[test]
    fn whole_numbers_are_as_in_the_cards() {
        // Nothing stops at what has no result.
        check("u32", "return a / (b & 3u);", |a, b| a / (b & 3).max(1));
        check("u32", "return a % (b & 3u);", |a, b| a % (b & 3).max(1));
        check("i32", "return i32(0x80000000u) / (i32(b % 3u) - 1);", |_, b| {
            i32::MIN.wrapping_div([-1, 1, 1][b as usize % 3])
        });
        check("i32", "return bitcast<i32>(a) >> (b & 31u);", |a, b| a as i32 >> (b & 31));
        check("i32", "return firstLeadingBit(bitcast<i32>(a));", |a, _| {
            let a = a as i32;
            31 - (a ^ (a >> 31)).leading_zeros() as i32
        });
        check("u32", "return countTrailingZeros(a & 0xf0u);", |a, _| (a & 0xf0).trailing_zeros());
        check("u32", "return extractBits(a, b & 31u, (b >> 8u) & 31u);", |a, b| {
            let (offset, count) = (b & 31, ((b >> 8) & 31).min(32 - (b & 31)));
            (a >> offset) & ((1u64 << count) - 1) as u32
        });
        check("u32", "return insertBits(a, b, 4u, 8u);", |a, b| a & !0xff0 | (b & 0xff) << 4);
        check("u32", "return a * 3u + 5u * b + (a ^ b) * 9u;", |a, b| {
            let three = a.wrapping_mul(3).wrapping_add(b.wrapping_mul(5));
            three.wrapping_add((a ^ b).wrapping_mul(9))
        });
        check("i32", "return i32(f32(a) - 3e9);", |a, _| (a as f32 - 3e9) as i32);
        check("i64", "return i64(bitcast<i32>(a)) * i64(b);", |a, b| {
            i64::from(a as i32) * i64::from(b)
        });
    }

    #[test]
    fn variables_with_parts_and_all_the_ways_to_go() {
        check("u32", "return TABLE[a % 5u] + TABLE[2];", |a, _| {
            [3, 1, 4, 1, 5][a as usize % 5] + 4
        });
        // Out of it, the last one.
        check("u32", "return TABLE[a | 8u];", |_, _| 5u32);
        check(
            "u32",
            "var v = vec4(a, b, 1u, 2u); v[b & 3u] = 9u; return v.wzyx[a & 3u];",
            |a, b| {
                let mut v = [a, b, 1, 2];
                v[b as usize & 3] = 9;
                v[3 - (a as usize & 3)]
            },
        );
        let lines = "var q = a; var p = Pair(a, vec3(b, 1u, 2u), array(7u, 8u));
            p.w.y += b; p.t[a & 1u] = b; bump(&q); return q ^ p.v ^ p.w.y ^ p.t[0];";
        check("u32", lines, |a, b| {
            a.wrapping_add(5) ^ a ^ b.wrapping_add(1) ^ if a & 1 == 0 { b } else { 7 }
        });
        let lines = "var s = 0u;
            for (var q = 0u; q < 9u; q++) {
                switch (a >> q) & 7u {
                    case 0u, 3u: { s += 1u; }
                    case 1u: { if q > 4u { continue; } s += 10u; }
                    case 2u: { break; }
                    default: { s ^= b; }
                }
                s += 1u;
            }
            return s;";
        check("u32", lines, |a, b| {
            let mut s = 0u32;
            for q in 0..9 {
                match (a >> q) & 7 {
                    0 | 3 => s = s.wrapping_add(1),
                    1 if q > 4 => continue,
                    1 => s = s.wrapping_add(10),
                    2 => {}
                    _ => s ^= b,
                }
                s = s.wrapping_add(1);
            }
            s
        });
        fn deep(mut x: u32, b: u32) -> u32 {
            while x >= 10 && x & 63 != 7 {
                x = (x / 2 + (b & 1)).wrapping_sub(1);
                if x == 77 {
                    break;
                }
            }
            if x < 10 { x } else { x + 1000 }
        }
        check("u32", "return deep(a, b) + deep(b, a);", |a, b| deep(a, b).wrapping_add(deep(b, a)));
    }

    #[test]
    fn floats_are_as_those_of_rust() {
        let near = |body: &str, same: fn(f64) -> f64| {
            let expected: f64 = (0..1000u32).map(|n| same(f64::from(n))).sum();
            for (kind, literal) in [("f32", "f"), ("f64", "lf")] {
                let body = body.replace('~', literal);
                let text = format!("fn value(n: u64) -> {kind} {{ let x = {kind}(n); {body} }}");
                let Number::Real(sum, lost) = of(&text, Join::Sum, 0, 1000) else {
                    panic!("it is not a float");
                };
                let far = (sum + lost - expected).abs() / expected.abs();
                // Rust adds them one after another here, and loses more than ours.
                assert!(
                    far < if kind == "f32" { 1e-6 } else { 1e-13 },
                    "{text}: {sum}, {expected}"
                );
            }
        };
        near("return 4.0~ / (1.0~ + x * x);", |x| 4.0 / (1.0 + x * x));
        near("return floor(x / 7.0~) + ceil(x / 3.0~) + round(x / 2.0~);", |x| {
            (x / 7.0).floor() + (x / 3.0).ceil() + (x / 2.0).round_ties_even()
        });
        near("return length(vec2(x, 2.0~)) + dot(vec2(x, 1.0~), vec2(2.0~, x));", |x| {
            x.hypot(2.0) + 3.0 * x
        });
        near("return clamp(x, 10.0~, 90.0~) - min(x, 5.0~);", |x| x.clamp(10.0, 90.0) - x.min(5.0));
        near("return (x / 8.0~ + 0.1~) / -0.25~;", |x| (x / 8.0 + 0.1) / -0.25);
        near("return x % 7.0~;", |x| x % 7.0);
        let text = "fn value(n: u64) -> f32 { return sin(f32(n)) + pow(f32(n), 0.5); }";
        let expected: f32 = 9f32.sin() + 9f32.powf(0.5);
        assert_eq!(of(text, Join::Max, 9, 1), Number::Real(expected.into(), 0.0));
    }

    #[test]
    fn joins_what_does_not_fit_in_64_bits() {
        let large = "fn value(n: u64) -> u64 { return 0xfffffffffffffff0lu + n; }";
        let first = i128::from(u64::MAX - 15);
        assert_eq!(of(large, Join::Sum, 0, 10), Number::Whole(first * 10 + 45));
        assert_eq!(of(large, Join::Max, 0, 10), Number::Whole(first + 9));
        let small = "fn value(n: u64) -> i64 { return -9223372036854775807li + i64(n); }";
        let least = -i128::from(i64::MAX);
        assert_eq!(of(small, Join::Sum, 0, 10), Number::Whole(least * 10 + 45));
        assert_eq!(of(small, Join::Min, 0, 10), Number::Whole(least));
        // All the bits of a number count when it becomes a float.
        let text = "fn value(n: u64) -> f32 { return f32(n); }";
        for n in [1 << 63, (1 << 63) + (1 << 39) + 1, u64::MAX, (1 << 24) + 1] {
            assert_eq!(of(text, Join::Sum, n, 1), Number::Real(f64::from(n as f32), 0.0));
        }
    }

    #[test]
    fn says_what_it_does_not_do() {
        let text = "fn value(n: u64) -> f32 { return f32(f16(1.0) * f16(n)); }";
        let kernel = compile(text, "test.wgsl", Join::Sum).unwrap();
        let error = Processor::new(&kernel).err().unwrap().to_string();
        assert!(error.contains("the processor does not do"), "{error}");
    }
}
