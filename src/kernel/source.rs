//! What a kernel is: a function of a number, `fn value(n: u64) -> u64`, in
//! WGSL. Around it goes what does it for many numbers at once and joins them.

use naga::back::spv;
use naga::proc::{BoundsCheckPolicies, BoundsCheckPolicy};
use naga::valid::{Capabilities, FunctionInfo, ModuleInfo, ValidationFlags, Validator};
use naga::{Block, Expression, Function, Handle, Module, ScalarKind, Statement, TypeInner};

use crate::Result;
use crate::join::Join;

/// Invocations in a group.
pub const GROUP: u32 = 128;
/// Totals that are kept apart until the end of a piece.
pub const WIDTH: u32 = 1 << 18;
/// In the line of whoever wrote the kernel, so that the errors name the right one.
const ENABLE: &str = "enable wgpu_f64, f16; ";
/// What the kernel may use of a card.
const ALLOWED: Capabilities = Capabilities::IMMEDIATES
    .union(Capabilities::SHADER_INT64)
    .union(Capabilities::FLOAT64)
    .union(Capabilities::SHADER_FLOAT16);

/// The type of the values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    U32,
    I32,
    U64,
    I64,
    F32,
    F64,
}

impl Kind {
    /// What they are added in: as large as it can be.
    fn total(self, join: Join) -> &'static str {
        match (self, join) {
            (Self::U32, Join::Sum) | (Self::U64, _) => "u64",
            (Self::I32, Join::Sum) | (Self::I64, _) => "i64",
            (Self::U32, _) => "u32",
            (Self::I32, _) => "i32",
            (Self::F32, _) => "f32",
            (Self::F64, _) => "f64",
        }
    }
}

pub struct Kernel {
    /// For the cards.
    pub words: Vec<u32>,
    /// Bytes of each of the totals that a card keeps.
    pub cell: u64,
    /// For the processor: only what was written, and which function it is.
    pub module: Module,
    pub info: ModuleInfo,
    pub value: Handle<Function>,
    pub kind: Kind,
    pub join: Join,
    pub uses_f64: bool,
    pub uses_f16: bool,
}

/// What each batch is told, in the order of `SobrasSpan` in the shader.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Batch {
    pub first: u64,
    /// Numbers for each of the `WIDTH` invocations, and how many have one more.
    pub rounds: u32,
    pub rest: u32,
    /// The totals that already have something.
    pub filled: u32,
    pub padding: u32,
}

/// Turns a kernel into what a card runs, or says what is wrong with it.
pub fn compile(text: &str, name: &str, join: Join) -> Result<Kernel> {
    let written = parse(text, name)?;
    let (value, kind) = kind_of(&written)?;
    let total = kind.total(join);
    let step = match join {
        Join::Sum => "total += next;",
        Join::Min => "total = min(total, next);",
        Join::Max => "total = max(total, next);",
    };
    // Long numbers are added in 128 bits, which are never full.
    let long = matches!(kind, Kind::U64 | Kind::I64) && join == Join::Sum;
    let (total, step) =
        if long { ("sobras_long", "total = sobras_add(total, next);") } else { (total, step) };
    let high = if kind == Kind::I64 { "bitcast<u64>(x >> 63u)" } else { "0lu" };
    let own = if kind == Kind::I64 { "i64" } else { "u64" };
    let helpers = format!(
        "fn sobras_long(x: {own}) -> vec2<u64> {{ return vec2<u64>(bitcast<u64>(x), {high}); }}
        fn sobras_add(x: vec2<u64>, y: vec2<u64>) -> vec2<u64> {{
            let low = x.x + y.x;
            return vec2<u64>(low, x.y + y.y + select(0lu, 1lu, low < y.x));
        }}"
    );
    let helpers = if long { helpers.as_str() } else { "" };
    // What a sum of short numbers loses by rounding is kept too.
    let careful = kind == Kind::F32 && join == Join::Sum;
    let keep = if careful {
        "let known = select(vec2<f32>(), sobras_totals[id.x], id.x < sobras_span.filled);
        let sum = known.x + total;
        let part = sum - known.x;
        let lost = (known.x - (sum - part)) + (total - part);
        sobras_totals[id.x] = vec2<f32>(sum, known.y + lost);"
            .to_owned()
    } else {
        format!(
            "if id.x < sobras_span.filled {{ let next = sobras_totals[id.x]; {step} }}
            sobras_totals[id.x] = total;"
        )
    };
    let cell = match (careful, long) {
        (true, _) => "vec2<f32>",
        (_, true) => "vec2<u64>",
        _ => total,
    };
    let whole = format!(
        "{text}
        {helpers}
        struct SobrasSpan {{ first: u64, rounds: u32, rest: u32, filled: u32 }}
        var<immediate> sobras_span: SobrasSpan;
        @group(0) @binding(0) var<storage, read_write> sobras_totals: array<{cell}>;
        @compute @workgroup_size({GROUP})
        fn sobras_main(@builtin(global_invocation_id) id: vec3<u32>) {{
            let rounds = sobras_span.rounds + select(0u, 1u, id.x < sobras_span.rest);
            if rounds == 0u {{ return; }}
            var n = sobras_span.first + u64(id.x);
            var total = {total}(value(n));
            for (var round = 1u; round < rounds; round++) {{
                n += {WIDTH}lu;
                let next = {total}(value(n));
                {step}
            }}
            {keep}
        }}"
    );
    let module = parse(&whole, name)?;
    let validate = |module: &Module, text: &str| {
        let valid = Validator::new(ValidationFlags::all(), ALLOWED).validate(module);
        valid.map_err(|error| error.emit_to_string_with_path(text, name))
    };
    let known = validate(&written, text)?;
    if written.functions.iter().any(|(at, one)| lends_a_part(&written, one, &known[at], &one.body))
    {
        return Err(format!(
            "{name}: a function can take a pointer to a variable, but not to a part of one"
        )
        .into());
    }
    let info = validate(&module, &whole)?;
    let unchecked = BoundsCheckPolicy::Unchecked;
    let options = spv::Options {
        lang_version: (1, 3),
        flags: spv::WriterFlags::empty(),
        bounds_check_policies: BoundsCheckPolicies {
            index: unchecked,
            buffer: unchecked,
            ..Default::default()
        },
        force_loop_bounding: false,
        ..Default::default()
    };
    let words = spv::write_vec(&module, &info, &options, None)
        .map_err(|error| format!("{name}: {error}"))?;
    let uses = |width| {
        module.types.iter().any(|(_, kind)| {
            let scalar = kind.inner.scalar();
            scalar.is_some_and(|scalar| scalar.kind == ScalarKind::Float && scalar.width == width)
        })
    };
    let (uses_f64, uses_f16) = (uses(8), uses(2));
    let cell = if long { 16 } else { 8 };
    let (module, info) = (written, known);
    Ok(Kernel { words, cell, module, info, value, kind, join, uses_f64, uses_f16 })
}

fn parse(text: &str, name: &str) -> Result<Module> {
    let text = format!("{ENABLE}{text}");
    let mut front = naga::front::wgsl::Frontend::new();
    front.parse(&text).map_err(|error| error.emit_to_string_with_path(&text, name).into())
}

/// Whether a function is called with a pointer to a part of a variable. The
/// cards have no way to do it, and naga stops the program instead of saying so.
fn lends_a_part(module: &Module, function: &Function, info: &FunctionInfo, block: &Block) -> bool {
    let within = |block| lends_a_part(module, function, info, block);
    let is_part = |of: Handle<Expression>| {
        let part = &function.expressions[of];
        matches!(part, Expression::Access { .. } | Expression::AccessIndex { .. })
            && info[of].ty.inner_with(&module.types).pointer_space().is_some()
    };
    block.iter().any(|statement| match statement {
        Statement::Block(block) => within(block),
        Statement::If { accept, reject, .. } => within(accept) || within(reject),
        Statement::Switch { cases, .. } => cases.iter().any(|case| within(&case.body)),
        Statement::Loop { body, continuing, .. } => within(body) || within(continuing),
        Statement::Call { arguments, .. } => arguments.iter().any(|one| is_part(*one)),
        _ => false,
    })
}

fn kind_of(module: &Module) -> Result<(Handle<Function>, Kind)> {
    let wanted = "a kernel is a function: fn value(n: u64) -> u64, or -> u32, i32, i64, f32 or f64";
    let named = |name: &Option<String>| name.as_deref() == Some("value");
    let (at, value) = module.functions.iter().find(|(_, one)| named(&one.name)).ok_or(wanted)?;
    let scalar = |kind| match module.types[kind].inner {
        TypeInner::Scalar(scalar) => Some((scalar.kind, scalar.width)),
        _ => None,
    };
    let [argument] = &value.arguments[..] else { return Err(wanted.into()) };
    if scalar(argument.ty) != Some((ScalarKind::Uint, 8)) {
        return Err(wanted.into());
    }
    let result = value.result.as_ref().and_then(|result| scalar(result.ty)).ok_or(wanted)?;
    let kind = match result {
        (ScalarKind::Uint, 4) => Kind::U32,
        (ScalarKind::Uint, 8) => Kind::U64,
        (ScalarKind::Sint, 4) => Kind::I32,
        (ScalarKind::Sint, 8) => Kind::I64,
        (ScalarKind::Float, 4) => Kind::F32,
        (ScalarKind::Float, 8) => Kind::F64,
        _ => return Err(wanted.into()),
    };
    Ok((at, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_every_type_and_every_way_to_join() {
        let types = ["u32", "i32", "u64", "i64", "f32", "f64"];
        for name in types {
            for join in [Join::Sum, Join::Min, Join::Max] {
                let text = format!("fn value(n: u64) -> {name} {{ return {name}(n); }}");
                let kernel = compile(&text, "kernel.wgsl", join);
                let kernel = kernel.unwrap_or_else(|error| panic!("{name}, {join:?}: {error}"));
                assert_eq!(kernel.words[0], 0x0723_0203);
                assert_eq!(kernel.uses_f64, name == "f64");
                assert!(crate::kernel::processor::Processor::new(&kernel).is_ok());
            }
        }
    }

    #[test]
    fn says_what_is_wrong_and_where() {
        let wrong = |text: &str| compile(text, "my.wgsl", Join::Sum).err().unwrap().to_string();
        let error = wrong("fn value(n: u64) -> u64 {\n    return m;\n}");
        assert!(error.contains("my.wgsl:2:12"), "{error}");
        let part = "struct Two { x: u32, y: u32 }
            fn add(x: ptr<function, u32>) { *x += 1u; }
            fn value(n: u64) -> u32 { var v = Two(1u, 2u); add(&v.x); return v.x; }";
        assert!(wrong(part).contains("to a part of one"));
        assert!(wrong("fn other(n: u64) -> u64 { return n; }").contains("fn value"));
        assert!(wrong("fn value(n: u32) -> u32 { return n; }").contains("fn value"));
        assert!(wrong("fn value(n: u64) -> bool { return true; }").contains("fn value"));
    }
}
