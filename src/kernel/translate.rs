//! A kernel in the terms of Cranelift, which makes machine code of it. What
//! has several numbers (vectors, arrays, structures) is taken apart, and every
//! call is written where it is made: there is no recursion in WGSL.

use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32, F64, I8, I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind, Type,
    Value, ValueDef,
};
use cranelift_frontend::{FunctionBuilder, Switch, Variable};
use naga::valid::{FunctionInfo, ModuleInfo};
use naga::{
    AddressSpace, ArraySize, BinaryOperator as Binary, Expression, Function, GlobalVariable,
    Handle, Literal, MathFunction as Math, Module, RelationalFunction, Scalar, ScalarKind,
    Statement, SwitchValue, TypeInner, UnaryOperator,
};

use crate::Result;

/// Numbers that a variable may have.
const LARGE: usize = 4096;
/// Bytes of the stack for the variables that need memory: a thread has 2 MB.
const ROOM: usize = 256 << 10;
/// Expressions, once each call is written where it is made.
const LONG: usize = 100_000;
/// What each number takes in memory, whatever it is.
const CELL: usize = 8;

/// Where a variable is.
#[derive(Clone)]
enum Place {
    Variables(Vec<Variable>),
    /// An address, and how many numbers after it.
    Memory(Value, usize),
}

impl Place {
    fn part(&self, offset: usize, count: usize) -> Self {
        match self {
            Self::Variables(all) => Self::Variables(all[offset..offset + count].to_vec()),
            Self::Memory(address, at) => Self::Memory(*address, at + offset),
        }
    }
}

#[derive(Clone)]
enum Thing {
    Values(Vec<Value>),
    Place(Place),
}

impl Thing {
    fn values(self) -> Result<Vec<Value>> {
        match self {
            Self::Values(values) => Ok(values),
            Self::Place(_) => not_here("a pointer as a value"),
        }
    }

    fn place(self) -> Result<Place> {
        match self {
            Self::Place(place) => Ok(place),
            Self::Values(_) => not_here("a value as a pointer"),
        }
    }
}

/// A function while it is written.
struct Frame<'a> {
    function: &'a Function,
    info: &'a FunctionInfo,
    arguments: Vec<Thing>,
    locals: Vec<Place>,
    known: HashMap<Handle<Expression>, Thing>,
    result: Vec<Variable>,
    exit: Block,
    /// Where `break` and `continue` go, from the outside to the inside.
    breaks: Vec<Block>,
    continues: Vec<Block>,
}

pub struct Translator<'a, 'b> {
    pub to: FunctionBuilder<'b>,
    pub module: &'a Module,
    pub info: &'a ModuleInfo,
    /// Whether the processor multiplies and adds at once.
    pub fused: bool,
    /// Whether some vector is indexed by what is not known until it runs.
    in_memory: bool,
    globals: HashMap<Handle<GlobalVariable>, Place>,
    signature: Signature,
    room: usize,
    long: usize,
}

fn not_here<T>(what: impl std::fmt::Display) -> Result<T> {
    Err(format!("the processor does not do {what}").into())
}

fn type_of(scalar: Scalar) -> Result<Type> {
    Ok(match (scalar.kind, scalar.width) {
        (ScalarKind::Bool, _) => I8,
        (ScalarKind::Uint | ScalarKind::Sint, 4) => I32,
        (ScalarKind::Uint | ScalarKind::Sint, 8) => I64,
        (ScalarKind::Float, 4) => F32,
        (ScalarKind::Float, 8) => F64,
        (kind, width) => return not_here(format_args!("{kind:?} of {width} bytes")),
    })
}

fn count(size: ArraySize) -> Result<usize> {
    match size {
        ArraySize::Constant(count) => Ok(count.get() as usize),
        _ => not_here("arrays without a known size"),
    }
}

/// The type and the bits of a number that is written in the kernel.
fn bits(literal: Literal) -> Result<(Type, u64)> {
    Ok(match literal {
        Literal::F64(value) => (F64, value.to_bits()),
        Literal::F32(value) => (F32, value.to_bits().into()),
        Literal::U32(value) => (I32, value.into()),
        Literal::I32(value) => (I32, (value as u32).into()),
        Literal::U64(value) => (I64, value),
        Literal::I64(value) => (I64, value as u64),
        Literal::Bool(value) => (I8, value.into()),
        other => return not_here(format_args!("{other:?}")),
    })
}

/// The functions that no instruction does.
fn library(function: Math, kind: Type) -> Option<usize> {
    macro_rules! one {
        ($name:ident) => {{
            extern "C" fn short(x: f32) -> f32 {
                x.$name()
            }
            extern "C" fn long(x: f64) -> f64 {
                x.$name()
            }
            if kind == F32 { short as *const () } else { long as *const () }
        }};
    }
    macro_rules! two {
        ($name:ident) => {{
            extern "C" fn short(x: f32, y: f32) -> f32 {
                x.$name(y)
            }
            extern "C" fn long(x: f64, y: f64) -> f64 {
                x.$name(y)
            }
            if kind == F32 { short as *const () } else { long as *const () }
        }};
    }
    let address = match function {
        Math::Cos => one!(cos),
        Math::Cosh => one!(cosh),
        Math::Sin => one!(sin),
        Math::Sinh => one!(sinh),
        Math::Tan => one!(tan),
        Math::Tanh => one!(tanh),
        Math::Acos => one!(acos),
        Math::Asin => one!(asin),
        Math::Atan => one!(atan),
        Math::Asinh => one!(asinh),
        Math::Acosh => one!(acosh),
        Math::Atanh => one!(atanh),
        Math::Exp => one!(exp),
        Math::Exp2 => one!(exp2),
        Math::Log => one!(ln),
        Math::Log2 => one!(log2),
        Math::Atan2 => two!(atan2),
        Math::Pow => two!(powf),
        _ => return None,
    };
    Some(address as usize)
}

impl<'a, 'b> Translator<'a, 'b> {
    pub fn new(
        to: FunctionBuilder<'b>,
        module: &'a Module,
        info: &'a ModuleInfo,
        signature: Signature,
        fused: bool,
    ) -> Self {
        // An array is always in memory. The rest only if it has to be.
        let in_memory = module.functions.iter().any(|(at, function)| {
            function.expressions.iter().any(|(_, expression)| match expression {
                Expression::Access { base, .. } => {
                    matches!(
                        info[at][*base].ty.inner_with(&module.types),
                        TypeInner::Pointer { .. } | TypeInner::ValuePointer { .. }
                    )
                }
                _ => false,
            })
        });
        let (globals, room, long) = (HashMap::new(), ROOM, LONG);
        Self { to, module, info, fused, in_memory, globals, signature, room, long }
    }

    /// The types of all the numbers that something of this type has.
    fn leaves(&self, inner: &TypeInner) -> Result<Vec<Type>> {
        let of = |ty: Handle<naga::Type>| self.leaves(&self.module.types[ty].inner);
        let leaves = match inner {
            TypeInner::Scalar(scalar) => vec![type_of(*scalar)?],
            TypeInner::Vector { size, scalar } => vec![type_of(*scalar)?; *size as usize],
            TypeInner::Matrix { columns, rows, scalar } => {
                vec![type_of(*scalar)?; *columns as usize * *rows as usize]
            }
            TypeInner::Array { base, size, .. } => {
                let (one, count) = (of(*base)?, count(*size)?);
                if one.len().saturating_mul(count) > LARGE {
                    return not_here(format_args!("variables of more than {LARGE} numbers"));
                }
                one.repeat(count)
            }
            TypeInner::Struct { members, .. } => {
                let members: Result<Vec<_>> = members.iter().map(|member| of(member.ty)).collect();
                members?.concat()
            }
            _ => return not_here("what is only for graphics"),
        };
        if leaves.len() > LARGE {
            return not_here(format_args!("variables of more than {LARGE} numbers"));
        }
        Ok(leaves)
    }

    /// Of something with parts: how many there are, and the numbers of each.
    /// Those of a structure are not alike, and have none.
    fn parts(&self, inner: &TypeInner) -> Result<(usize, usize)> {
        Ok(match inner {
            TypeInner::Vector { size, .. } => (*size as usize, 1),
            TypeInner::Matrix { columns, rows, .. } => (*columns as usize, *rows as usize),
            TypeInner::Array { base, size, .. } => {
                (count(*size)?, self.leaves(&self.module.types[*base].inner)?.len())
            }
            _ => return not_here("an index of this"),
        })
    }

    /// Where the numbers of a part begin, and how many there are.
    fn part(&self, inner: &TypeInner, index: usize) -> Result<(usize, usize)> {
        if let TypeInner::Struct { members, .. } = inner {
            let mut offset = 0;
            for (at, member) in members.iter().enumerate() {
                let count = self.leaves(&self.module.types[member.ty].inner)?.len();
                if at == index {
                    return Ok((offset, count));
                }
                offset += count;
            }
        }
        let (_, each) = self.parts(inner)?;
        Ok((index * each, each))
    }

    fn inner(&self, frame: &Frame<'a>, of: Handle<Expression>) -> &'a TypeInner {
        frame.info[of].ty.inner_with(&self.module.types)
    }

    /// The type that something points to, if it does.
    fn pointed(&self, inner: &TypeInner) -> Option<TypeInner> {
        match *inner {
            TypeInner::Pointer { base, .. } => Some(self.module.types[base].inner.clone()),
            TypeInner::ValuePointer { size: Some(size), scalar, .. } => {
                Some(TypeInner::Vector { size, scalar })
            }
            TypeInner::ValuePointer { size: None, scalar, .. } => Some(TypeInner::Scalar(scalar)),
            _ => None,
        }
    }

    fn scalar(&self, frame: &Frame<'a>, of: Handle<Expression>) -> Result<Scalar> {
        match self.inner(frame, of).scalar() {
            Some(scalar) => Ok(scalar),
            None => not_here("this with something that has no numbers"),
        }
    }

    pub fn number(&mut self, kind: Type, bits: u64) -> Value {
        match kind {
            F32 => self.to.ins().f32const(f32::from_bits(bits as u32)),
            F64 => self.to.ins().f64const(f64::from_bits(bits)),
            _ => self.to.ins().iconst(kind, bits as i64),
        }
    }

    /// One that both types of float have exactly.
    fn float(&mut self, kind: Type, value: f32) -> Value {
        let long = f64::from(value).to_bits();
        self.number(kind, if kind == F32 { value.to_bits().into() } else { long })
    }

    /// The bits of a whole number that is known now.
    fn known(&self, value: Value) -> Option<i64> {
        use cranelift_codegen::ir::InstructionData::UnaryImm;
        let ValueDef::Result(from, _) = self.to.func.dfg.value_def(value) else { return None };
        match self.to.func.dfg.insts[from] {
            UnaryImm { imm, .. } => Some(imm.bits()),
            _ => None,
        }
    }

    fn constant(&self, of: Handle<Expression>) -> Result<Vec<(Type, u64)>> {
        let types = &self.module.types;
        Ok(match &self.module.global_expressions[of] {
            Expression::Literal(literal) => vec![bits(*literal)?],
            Expression::Constant(constant) => {
                self.constant(self.module.constants[*constant].init)?
            }
            Expression::ZeroValue(ty) => {
                self.leaves(&types[*ty].inner)?.into_iter().map(|kind| (kind, 0)).collect()
            }
            Expression::Compose { components, .. } => {
                let parts: Result<Vec<_>> =
                    components.iter().map(|part| self.constant(*part)).collect();
                parts?.concat()
            }
            Expression::Splat { size, value } => self.constant(*value)?.repeat(*size as usize),
            _ => return not_here("a constant like this"),
        })
    }

    fn memory(&mut self, count: usize) -> Result<Place> {
        let bytes = count * CELL;
        self.room = match self.room.checked_sub(bytes) {
            Some(room) => room,
            None => return not_here("so much memory for variables"),
        };
        let slot = StackSlotData::new(StackSlotKind::ExplicitSlot, bytes as u32, 3);
        let slot = self.to.create_sized_stack_slot(slot);
        Ok(Place::Memory(self.to.ins().stack_addr(I64, slot, 0), 0))
    }

    /// Makes a variable, with what it has at first.
    fn variable(&mut self, ty: Handle<naga::Type>, first: Option<Vec<Value>>) -> Result<Place> {
        let inner = &self.module.types[ty].inner;
        let kinds = self.leaves(inner)?;
        let place = if self.has_array(inner) || (self.in_memory && kinds.len() > 1) {
            self.memory(kinds.len())?
        } else {
            Place::Variables(kinds.iter().map(|kind| self.to.declare_var(*kind)).collect())
        };
        let first = match first {
            Some(first) => first,
            None => kinds.iter().map(|kind| self.number(*kind, 0)).collect(),
        };
        self.store(&place, &first);
        Ok(place)
    }

    fn has_array(&self, inner: &TypeInner) -> bool {
        match inner {
            TypeInner::Array { .. } => true,
            TypeInner::Struct { members, .. } => {
                members.iter().any(|member| self.has_array(&self.module.types[member.ty].inner))
            }
            _ => false,
        }
    }

    fn store(&mut self, place: &Place, values: &[Value]) {
        for (at, value) in values.iter().enumerate() {
            match place {
                Place::Variables(all) => self.to.def_var(all[at], *value),
                Place::Memory(address, first) => {
                    let offset = ((first + at) * CELL) as i32;
                    self.to.ins().store(MemFlagsData::trusted(), *value, *address, offset);
                }
            }
        }
    }

    fn load(&mut self, place: &Place, kinds: &[Type]) -> Vec<Value> {
        let read = |(at, kind): (usize, &Type)| match place {
            Place::Variables(all) => self.to.use_var(all[at]),
            Place::Memory(address, first) => {
                let offset = ((first + at) * CELL) as i32;
                self.to.ins().load(*kind, MemFlagsData::trusted(), *address, offset)
            }
        };
        kinds.iter().enumerate().map(read).collect()
    }

    /// The part of something in memory that an index says. One that is out of
    /// it takes the last: nothing is read or written anywhere else.
    fn indexed(&mut self, place: &Place, inner: &TypeInner, index: Value) -> Result<Place> {
        let (count, each) = self.parts(inner)?;
        let Place::Memory(address, first) = place else {
            return not_here("an index of this");
        };
        let long = self.to.func.dfg.value_type(index) == I64;
        let index = if long { index } else { self.to.ins().uextend(I64, index) };
        let last = self.number(I64, count as u64 - 1);
        let index = self.to.ins().umin(index, last);
        let step = self.number(I64, (each * CELL) as u64);
        let offset = self.to.ins().imul(index, step);
        Ok(Place::Memory(self.to.ins().iadd(*address, offset), *first))
    }

    /// Does one thing with each number of some vectors. What is alone goes with
    /// all of the others.
    fn each(
        &mut self,
        lists: &[&[Value]],
        mut with: impl FnMut(&mut Self, &[Value]) -> Value,
    ) -> Vec<Value> {
        let count = lists.iter().map(|list| list.len()).max().unwrap_or(0);
        let mut row = Vec::with_capacity(lists.len());
        (0..count)
            .map(|at| {
                row.clear();
                row.extend(
                    lists.iter().map(|list| if list.len() == 1 { list[0] } else { list[at] }),
                );
                with(self, &row)
            })
            .collect()
    }

    /// The value of the function for this number.
    pub fn value(&mut self, of: Handle<Function>, n: Value) -> Result<Value> {
        self.globals.clear();
        for (at, global) in self.module.global_variables.iter() {
            if global.space != AddressSpace::Private {
                return not_here("variables that are not of the kernel");
            }
            let first = match global.init {
                Some(init) => {
                    let first = self.constant(init)?;
                    Some(first.into_iter().map(|(kind, bits)| self.number(kind, bits)).collect())
                }
                None => None,
            };
            let place = self.variable(global.ty, first)?;
            self.globals.insert(at, place);
        }
        Ok(self.call(of, vec![Thing::Values(vec![n])])?[0])
    }

    fn call(&mut self, of: Handle<Function>, arguments: Vec<Thing>) -> Result<Vec<Value>> {
        let function = &self.module.functions[of];
        let kinds = match &function.result {
            Some(result) => self.leaves(&self.module.types[result.ty].inner)?,
            None => Vec::new(),
        };
        let result: Vec<Variable> = kinds.iter().map(|kind| self.to.declare_var(*kind)).collect();
        let mut frame = Frame {
            function,
            info: &self.info[of],
            arguments,
            locals: Vec::new(),
            known: HashMap::new(),
            result,
            exit: self.to.create_block(),
            breaks: Vec::new(),
            continues: Vec::new(),
        };
        for (_, local) in function.local_variables.iter() {
            let first = match local.init {
                Some(init) => Some(self.expression(&frame, init)?.values()?),
                None => None,
            };
            let place = self.variable(local.ty, first)?;
            frame.locals.push(place);
        }
        if !self.block(&mut frame, &function.body)? {
            self.to.ins().jump(frame.exit, &[]);
        }
        self.enter(frame.exit);
        Ok(frame.result.iter().map(|variable| self.to.use_var(*variable)).collect())
    }

    /// Goes on in a block that nothing else will jump to.
    fn enter(&mut self, block: Block) {
        self.to.switch_to_block(block);
        self.to.seal_block(block);
    }

    /// Returns whether it left, and what comes after it never happens.
    fn block(&mut self, frame: &mut Frame<'a>, block: &'a naga::Block) -> Result<bool> {
        for statement in block.iter() {
            if self.statement(frame, statement)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn values(&mut self, frame: &Frame<'a>, of: Handle<Expression>) -> Result<Vec<Value>> {
        self.expression(frame, of)?.values()
    }

    fn one(&mut self, frame: &Frame<'a>, of: Handle<Expression>) -> Result<Value> {
        Ok(self.values(frame, of)?[0])
    }

    fn statement(&mut self, frame: &mut Frame<'a>, statement: &'a Statement) -> Result<bool> {
        match statement {
            Statement::Emit(range) => {
                for expression in range.clone() {
                    let thing = self.expression(frame, expression)?;
                    frame.known.insert(expression, thing);
                }
            }
            Statement::Block(block) => return self.block(frame, block),
            Statement::If { condition, accept, reject } => {
                let condition = self.one(frame, *condition)?;
                let (yes, no) = (self.to.create_block(), self.to.create_block());
                let after = self.to.create_block();
                self.to.ins().brif(condition, yes, &[], no, &[]);
                let mut left = true;
                for (start, block) in [(yes, accept), (no, reject)] {
                    self.enter(start);
                    if !self.block(frame, block)? {
                        self.to.ins().jump(after, &[]);
                        left = false;
                    }
                }
                if left {
                    return Ok(true);
                }
                self.enter(after);
            }
            Statement::Switch { selector, cases } => {
                let selector = self.one(frame, *selector)?;
                let blocks: Vec<Block> = cases.iter().map(|_| self.to.create_block()).collect();
                let after = self.to.create_block();
                let (mut switch, mut otherwise) = (Switch::new(), after);
                for (case, block) in cases.iter().zip(&blocks) {
                    match case.value {
                        SwitchValue::I32(value) => switch.set_entry((value as u32).into(), *block),
                        SwitchValue::U32(value) => switch.set_entry(value.into(), *block),
                        SwitchValue::Default => otherwise = *block,
                    }
                }
                switch.emit(&mut self.to, selector, otherwise);
                frame.breaks.push(after);
                for (at, case) in cases.iter().enumerate() {
                    self.enter(blocks[at]);
                    if !self.block(frame, &case.body)? {
                        let next = if case.fall_through { blocks.get(at + 1) } else { None };
                        self.to.ins().jump(*next.unwrap_or(&after), &[]);
                    }
                }
                frame.breaks.pop();
                self.enter(after);
            }
            Statement::Loop { body, continuing, break_if } => {
                let (start, next) = (self.to.create_block(), self.to.create_block());
                let after = self.to.create_block();
                self.to.ins().jump(start, &[]);
                self.to.switch_to_block(start);
                frame.breaks.push(after);
                frame.continues.push(next);
                if !self.block(frame, body)? {
                    self.to.ins().jump(next, &[]);
                }
                self.enter(next);
                self.block(frame, continuing)?;
                match break_if {
                    Some(condition) => {
                        let condition = self.one(frame, *condition)?;
                        self.to.ins().brif(condition, after, &[], start, &[]);
                    }
                    None => {
                        self.to.ins().jump(start, &[]);
                    }
                }
                frame.breaks.pop();
                frame.continues.pop();
                self.to.seal_block(start);
                self.enter(after);
            }
            Statement::Break | Statement::Continue => {
                let all = if matches!(statement, Statement::Break) {
                    &frame.breaks
                } else {
                    &frame.continues
                };
                let to = *all.last().ok_or("there is no loop to leave")?;
                self.to.ins().jump(to, &[]);
                return Ok(true);
            }
            Statement::Return { value } => {
                if let Some(value) = value {
                    let values = self.values(frame, *value)?;
                    self.store(&Place::Variables(frame.result.clone()), &values);
                }
                self.to.ins().jump(frame.exit, &[]);
                return Ok(true);
            }
            Statement::Store { pointer, value } => {
                let place = self.expression(frame, *pointer)?.place()?;
                let values = self.values(frame, *value)?;
                self.store(&place, &values);
            }
            Statement::Call { function, arguments, result } => {
                let arguments: Result<Vec<Thing>> =
                    arguments.iter().map(|one| self.expression(frame, *one)).collect();
                let values = self.call(*function, arguments?)?;
                if let Some(result) = result {
                    frame.known.insert(*result, Thing::Values(values));
                }
            }
            _ => return not_here("what is only for graphics cards"),
        }
        Ok(false)
    }

    fn expression(&mut self, frame: &Frame<'a>, of: Handle<Expression>) -> Result<Thing> {
        if let Some(thing) = frame.known.get(&of) {
            return Ok(thing.clone());
        }
        self.long = match self.long.checked_sub(1) {
            Some(long) => long,
            None => return not_here("a kernel this long"),
        };
        let expressions = &frame.function.expressions;
        Ok(Thing::Values(match &expressions[of] {
            Expression::Literal(literal) => {
                let (kind, bits) = bits(*literal)?;
                vec![self.number(kind, bits)]
            }
            Expression::Constant(constant) => {
                let all = self.constant(self.module.constants[*constant].init)?;
                all.into_iter().map(|(kind, bits)| self.number(kind, bits)).collect()
            }
            Expression::ZeroValue(ty) => {
                let kinds = self.leaves(&self.module.types[*ty].inner)?;
                kinds.into_iter().map(|kind| self.number(kind, 0)).collect()
            }
            Expression::Compose { components, .. } => {
                let parts: Result<Vec<_>> =
                    components.iter().map(|part| self.values(frame, *part)).collect();
                parts?.concat()
            }
            Expression::Splat { size, value } => self.values(frame, *value)?.repeat(*size as usize),
            Expression::Swizzle { size, vector, pattern } => {
                let vector = self.values(frame, *vector)?;
                pattern[..*size as usize].iter().map(|from| vector[*from as usize]).collect()
            }
            Expression::FunctionArgument(at) => return Ok(frame.arguments[*at as usize].clone()),
            Expression::GlobalVariable(at) => return Ok(Thing::Place(self.globals[at].clone())),
            Expression::LocalVariable(at) => {
                return Ok(Thing::Place(frame.locals[at.index()].clone()));
            }
            Expression::AccessIndex { base, index } => {
                let (inner, index) = (self.inner(frame, *base), *index as usize);
                let whole = self.expression(frame, *base)?;
                match whole {
                    Thing::Place(place) => {
                        let inner = self.pointed(inner).ok_or("it points to nothing")?;
                        let (offset, count) = self.part(&inner, index)?;
                        return Ok(Thing::Place(place.part(offset, count)));
                    }
                    Thing::Values(values) => {
                        let (offset, count) = self.part(inner, index)?;
                        values[offset..offset + count].to_vec()
                    }
                }
            }
            Expression::Access { base, index } => {
                let index = self.one(frame, *index)?;
                let inner = self.inner(frame, *base);
                if let Some(inner) = self.pointed(inner) {
                    let place = self.expression(frame, *base)?.place()?;
                    return Ok(Thing::Place(self.indexed(&place, &inner, index)?));
                }
                let place = if let Expression::Constant(constant) = expressions[*base] {
                    // A table is written once, and stays as long as the program.
                    let table = self.constant(self.module.constants[constant].init)?;
                    let table: Vec<u64> = table.into_iter().map(|(_, bits)| bits).collect();
                    let address = table.leak().as_ptr() as u64;
                    Place::Memory(self.number(I64, address), 0)
                } else {
                    let values = self.values(frame, *base)?;
                    let place = self.memory(values.len())?;
                    self.store(&place, &values);
                    place
                };
                let kinds = self.leaves(self.inner(frame, of))?;
                let part = self.indexed(&place, inner, index)?;
                self.load(&part, &kinds)
            }
            Expression::Load { pointer } => {
                let kinds = self.leaves(self.inner(frame, of))?;
                let place = self.expression(frame, *pointer)?.place()?;
                self.load(&place, &kinds)
            }
            Expression::Unary { op, expr } => {
                let float = self.scalar(frame, *expr)?.kind == ScalarKind::Float;
                let values = self.values(frame, *expr)?;
                self.each(&[&values], |this, x| match op {
                    UnaryOperator::Negate if float => this.to.ins().fneg(x[0]),
                    UnaryOperator::Negate => this.to.ins().ineg(x[0]),
                    UnaryOperator::BitwiseNot => this.to.ins().bnot(x[0]),
                    UnaryOperator::LogicalNot => this.is_zero(x[0]),
                })
            }
            Expression::Binary { op, left, right } => {
                let scalar = self.scalar(frame, *left)?;
                let (x, y) = (self.values(frame, *left)?, self.values(frame, *right)?);
                let (one, two) = (self.inner(frame, *left), self.inner(frame, *right));
                match (one, two) {
                    (TypeInner::Scalar(_), _) | (_, TypeInner::Scalar(_)) => {}
                    (TypeInner::Matrix { columns, .. }, _) if *op == Binary::Multiply => {
                        return Ok(Thing::Values(self.product(&x, &y, *columns as usize)));
                    }
                    (_, TypeInner::Matrix { rows, .. }) if *op == Binary::Multiply => {
                        return Ok(Thing::Values(self.product(&x, &y, *rows as usize)));
                    }
                    _ => {}
                }
                self.each(&[&x, &y], |this, v| this.binary(*op, scalar.kind, v[0], v[1]))
            }
            Expression::Select { condition, accept, reject } => {
                let condition = self.values(frame, *condition)?;
                let (yes, no) = (self.values(frame, *accept)?, self.values(frame, *reject)?);
                self.each(&[&condition, &yes, &no], |this, v| {
                    this.to.ins().select(v[0], v[1], v[2])
                })
            }
            Expression::Relational { fun, argument } => {
                let values = self.values(frame, *argument)?;
                match fun {
                    RelationalFunction::All | RelationalFunction::Any => {
                        let all = matches!(fun, RelationalFunction::All);
                        let mut rest = values.into_iter();
                        let first = rest.next().ok_or("a vector without numbers")?;
                        vec![rest.fold(first, |x, y| {
                            if all { self.to.ins().band(x, y) } else { self.to.ins().bor(x, y) }
                        })]
                    }
                    _ => return not_here(format_args!("{fun:?}")),
                }
            }
            Expression::As { expr, target } => {
                let from = self.scalar(frame, *expr)?;
                let values = self.values(frame, *expr)?;
                let kind = type_of(*target)?;
                self.each(&[&values], |this, x| this.convert(x[0], from.kind, target.kind, kind))
            }
            Expression::Bitcast { expr, .. } => {
                let kinds = self.leaves(self.inner(frame, of))?;
                let values = self.values(frame, *expr)?;
                let of = |value: &Value| self.to.func.dfg.value_type(*value);
                if values.len() != kinds.len()
                    || values.iter().zip(&kinds).any(|(from, to)| of(from).bits() != to.bits())
                {
                    return not_here("a change of size without converting");
                }
                let kind = kinds[0];
                self.each(&[&values], |this, x| {
                    if this.to.func.dfg.value_type(x[0]) == kind {
                        return x[0];
                    }
                    this.to.ins().bitcast(kind, MemFlagsData::new(), x[0])
                })
            }
            Expression::Math { fun, arg, arg1, arg2, arg3 } => {
                let kind = self.scalar(frame, *arg)?.kind;
                let mut arguments = Vec::new();
                for argument in [Some(*arg), *arg1, *arg2, *arg3].into_iter().flatten() {
                    arguments.push(self.values(frame, argument)?);
                }
                self.math(*fun, kind, &arguments)?
            }
            _ => return not_here("what is only for graphics cards"),
        }))
    }

    fn is_zero(&mut self, value: Value) -> Value {
        let zero = self.number(self.to.func.dfg.value_type(value), 0);
        self.to.ins().icmp(IntCC::Equal, value, zero)
    }

    /// Of matrices by columns. A vector is one with a single column, or row.
    fn product(&mut self, left: &[Value], right: &[Value], shared: usize) -> Vec<Value> {
        let rows = left.len() / shared;
        let mut all = Vec::new();
        for column in right.chunks(shared) {
            for row in 0..rows {
                let across: Vec<Value> = (0..shared).map(|at| left[at * rows + row]).collect();
                all.push(self.dot(ScalarKind::Float, &across, column));
            }
        }
        all
    }

    fn dot(&mut self, kind: ScalarKind, one: &[Value], two: &[Value]) -> Value {
        let parts =
            self.each(&[one, two], |this, v| this.binary(Binary::Multiply, kind, v[0], v[1]));
        let mut rest = parts.into_iter();
        let first = rest.next().expect("a vector has two numbers at least");
        rest.fold(first, |x, y| self.binary(Binary::Add, kind, x, y))
    }

    fn binary(&mut self, op: Binary, kind: ScalarKind, x: Value, y: Value) -> Value {
        let (float, signed) = (kind == ScalarKind::Float, kind == ScalarKind::Sint);
        let compare = match op {
            Binary::Equal => Some((FloatCC::Equal, IntCC::Equal, IntCC::Equal)),
            Binary::NotEqual => Some((FloatCC::NotEqual, IntCC::NotEqual, IntCC::NotEqual)),
            Binary::Less => {
                Some((FloatCC::LessThan, IntCC::SignedLessThan, IntCC::UnsignedLessThan))
            }
            Binary::LessEqual => Some((
                FloatCC::LessThanOrEqual,
                IntCC::SignedLessThanOrEqual,
                IntCC::UnsignedLessThanOrEqual,
            )),
            Binary::Greater => {
                Some((FloatCC::GreaterThan, IntCC::SignedGreaterThan, IntCC::UnsignedGreaterThan))
            }
            Binary::GreaterEqual => Some((
                FloatCC::GreaterThanOrEqual,
                IntCC::SignedGreaterThanOrEqual,
                IntCC::UnsignedGreaterThanOrEqual,
            )),
            _ => None,
        };
        if let Some((of_floats, of_signed, of_unsigned)) = compare {
            return match kind {
                ScalarKind::Float => self.to.ins().fcmp(of_floats, x, y),
                ScalarKind::Sint => self.to.ins().icmp(of_signed, x, y),
                _ => self.to.ins().icmp(of_unsigned, x, y),
            };
        }
        match op {
            Binary::Add if float => self.to.ins().fadd(x, y),
            Binary::Add => self.to.ins().iadd(x, y),
            Binary::Subtract if float => self.to.ins().fsub(x, y),
            Binary::Subtract => self.to.ins().isub(x, y),
            Binary::Multiply if float => self.to.ins().fmul(x, y),
            // By 3, 5 and 9 with an addition, which takes a third of the time.
            Binary::Multiply => match (self.known(x), self.known(y)) {
                (Some(times @ (3 | 5 | 9)), _) => self.few_times(y, times),
                (_, Some(times @ (3 | 5 | 9))) => self.few_times(x, times),
                _ => self.to.ins().imul(x, y),
            },
            Binary::Divide if float => match self.inverse(y) {
                Some(inverse) => self.to.ins().fmul(x, inverse),
                None => self.to.ins().fdiv(x, y),
            },
            Binary::Modulo if float => {
                let times = self.to.ins().fdiv(x, y);
                let times = self.to.ins().trunc(times);
                let part = self.to.ins().fmul(times, y);
                self.to.ins().fsub(x, part)
            }
            Binary::Divide | Binary::Modulo => {
                let y = self.divisor(x, y, signed);
                match (op, signed) {
                    (Binary::Divide, true) => self.to.ins().sdiv(x, y),
                    (Binary::Divide, false) => self.to.ins().udiv(x, y),
                    (_, true) => self.to.ins().srem(x, y),
                    (_, false) => self.to.ins().urem(x, y),
                }
            }
            Binary::And | Binary::LogicalAnd => self.to.ins().band(x, y),
            Binary::InclusiveOr | Binary::LogicalOr => self.to.ins().bor(x, y),
            Binary::ExclusiveOr => self.to.ins().bxor(x, y),
            Binary::ShiftLeft => self.to.ins().ishl(x, y),
            Binary::ShiftRight if signed => self.to.ins().sshr(x, y),
            Binary::ShiftRight => self.to.ins().ushr(x, y),
            _ => unreachable!("the comparisons are above"),
        }
    }

    /// One divided by a power of two, which is exact: multiplying by it gives
    /// the same as dividing, and sooner.
    fn inverse(&mut self, value: Value) -> Option<Value> {
        use cranelift_codegen::ir::InstructionData::{UnaryIeee32, UnaryIeee64};
        let ValueDef::Result(from, _) = self.to.func.dfg.value_def(value) else { return None };
        let (kind, value) = match self.to.func.dfg.insts[from] {
            UnaryIeee32 { imm, .. } => (F32, f64::from(f32::from_bits(imm.bits()))),
            UnaryIeee64 { imm, .. } => (F64, f64::from_bits(imm.bits())),
            _ => return None,
        };
        let power = value.is_normal() && value.to_bits().trailing_zeros() >= 52;
        // Far from the ends, where the inverse could lose something.
        if !power || !(1e-30..1e30).contains(&value.abs()) {
            return None;
        }
        let inverse = value.recip();
        let bits = if kind == F32 { (inverse as f32).to_bits().into() } else { inverse.to_bits() };
        Some(self.number(kind, bits))
    }

    fn few_times(&mut self, x: Value, times: i64) -> Value {
        let by = self.number(I32, u64::from((times - 1).trailing_zeros()));
        let more = self.to.ins().ishl(x, by);
        self.to.ins().iadd(x, more)
    }

    /// A processor stops at a division that has no result. WGSL divides by one.
    fn divisor(&mut self, x: Value, y: Value, signed: bool) -> Value {
        let kind = self.to.func.dfg.value_type(y);
        let all = u64::MAX >> (64 - kind.bits());
        if self.known(y).is_some_and(|y| y != 0 && (!signed || y as u64 & all != all)) {
            return y;
        }
        let one = self.number(kind, 1);
        let mut wrong = self.is_zero(y);
        if signed {
            let (least, minus) = (self.number(kind, all / 2 + 1), self.number(kind, all));
            let least = self.to.ins().icmp(IntCC::Equal, x, least);
            let minus = self.to.ins().icmp(IntCC::Equal, y, minus);
            let both = self.to.ins().band(least, minus);
            wrong = self.to.ins().bor(wrong, both);
        }
        self.to.ins().select(wrong, one, y)
    }

    fn convert(&mut self, x: Value, from: ScalarKind, to: ScalarKind, kind: Type) -> Value {
        let own = self.to.func.dfg.value_type(x);
        let whole = |kind| kind != ScalarKind::Float;
        match (from, to) {
            (ScalarKind::Bool, ScalarKind::Bool) => x,
            (ScalarKind::Float, ScalarKind::Bool) => {
                let zero = self.number(own, 0);
                self.to.ins().fcmp(FloatCC::NotEqual, x, zero)
            }
            (_, ScalarKind::Bool) => {
                let zero = self.number(own, 0);
                self.to.ins().icmp(IntCC::NotEqual, x, zero)
            }
            (from, to) if whole(from) && whole(to) => {
                if kind == own {
                    x
                } else if kind.bits() < own.bits() {
                    self.to.ins().ireduce(kind, x)
                } else if from == ScalarKind::Sint {
                    self.to.ins().sextend(kind, x)
                } else {
                    self.to.ins().uextend(kind, x)
                }
            }
            (ScalarKind::Sint, _) => self.to.ins().fcvt_from_sint(kind, x),
            (ScalarKind::Bool, _) => {
                let x = self.to.ins().uextend(I32, x);
                self.to.ins().fcvt_from_uint(kind, x)
            }
            (ScalarKind::Uint, _) if own == I64 => self.long_to_float(x, kind),
            (ScalarKind::Uint, _) => self.to.ins().fcvt_from_uint(kind, x),
            (_, ScalarKind::Sint | ScalarKind::Uint) => {
                // The most is the last float that fits, as in the cards.
                let over = 2f64.powi(kind.bits() as i32 - i32::from(to == ScalarKind::Sint));
                let last = if own == F32 {
                    u64::from((over as f32).to_bits()) - 1
                } else {
                    over.to_bits() - 1
                };
                let last = self.number(own, last);
                let x = self.choose(ScalarKind::Float, true, last, x);
                if to == ScalarKind::Sint {
                    self.to.ins().fcvt_to_sint_sat(kind, x)
                } else {
                    self.to.ins().fcvt_to_uint_sat(kind, x)
                }
            }
            _ if kind == own => x,
            _ if kind == F64 => self.to.ins().fpromote(kind, x),
            _ => self.to.ins().fdemote(kind, x),
        }
    }

    /// What Cranelift does for this on x86 waits for the last one that it did,
    /// and a loop goes several times slower.
    fn long_to_float(&mut self, x: Value, kind: Type) -> Value {
        if self.is_positive(x) {
            return self.to.ins().fcvt_from_sint(kind, x);
        }
        // One that would be negative goes as its half, that rounds the same if
        // the bit that is lost stays in the last one.
        let (zero, one) = (self.number(I64, 0), self.number(I64, 1));
        let large = self.to.ins().icmp(IntCC::SignedLessThan, x, zero);
        let (half, last) = (self.to.ins().ushr(x, one), self.to.ins().band(x, one));
        let half = self.to.ins().bor(half, last);
        let x = self.to.ins().select(large, half, x);
        let x = self.to.ins().fcvt_from_sint(kind, x);
        let twice = self.to.ins().fadd(x, x);
        self.to.ins().select(large, twice, x)
    }

    /// Whether it is seen in how it was made that its first bit is zero.
    fn is_positive(&self, value: Value) -> bool {
        use cranelift_codegen::ir::InstructionData::Binary;
        use cranelift_codegen::ir::Opcode;
        let ValueDef::Result(from, _) = self.to.func.dfg.value_def(value) else { return false };
        match self.to.func.dfg.insts[from] {
            Binary { opcode: Opcode::Ushr, args } => {
                self.known(args[1]).is_some_and(|by| by & 63 != 0)
            }
            Binary { opcode: Opcode::Band, args } => {
                args.iter().any(|one| self.known(*one).is_some_and(|mask| mask >= 0))
            }
            _ => false,
        }
    }

    /// Of two numbers, the least or the most.
    fn choose(&mut self, kind: ScalarKind, least: bool, x: Value, y: Value) -> Value {
        match (kind, least) {
            (ScalarKind::Float, _) => {
                let (low, high) = if least { (x, y) } else { (y, x) };
                let first = self.to.ins().fcmp(FloatCC::LessThan, low, high);
                self.to.ins().select(first, x, y)
            }
            (ScalarKind::Sint, true) => self.to.ins().smin(x, y),
            (ScalarKind::Sint, false) => self.to.ins().smax(x, y),
            (_, true) => self.to.ins().umin(x, y),
            (_, false) => self.to.ins().umax(x, y),
        }
    }

    fn math(&mut self, fun: Math, kind: ScalarKind, all: &[Vec<Value>]) -> Result<Vec<Value>> {
        let float = kind == ScalarKind::Float;
        let own = self.to.func.dfg.value_type(all[0][0]);
        let bits = u64::from(own.bits());
        if float && let Some(address) = library(fun, own) {
            let mut signature = self.signature.clone();
            signature.params = vec![AbiParam::new(own); all.len()];
            signature.returns = vec![AbiParam::new(own)];
            let signature = self.to.import_signature(signature);
            let lists: Vec<&[Value]> = all.iter().map(Vec::as_slice).collect();
            return Ok(self.each(&lists, |this, v| {
                let address = this.number(I64, address as u64);
                let call = this.to.ins().call_indirect(signature, address, v);
                this.to.inst_results(call)[0]
            }));
        }
        // What takes whole vectors.
        match fun {
            Math::Dot => return Ok(vec![self.dot(kind, &all[0], &all[1])]),
            Math::Length | Math::Distance | Math::Normalize => {
                let vector = if fun == Math::Distance {
                    self.each(&[&all[0], &all[1]], |this, v| this.to.ins().fsub(v[0], v[1]))
                } else {
                    all[0].clone()
                };
                let square = self.dot(kind, &vector, &vector);
                let length = self.to.ins().sqrt(square);
                if fun != Math::Normalize {
                    return Ok(vec![length]);
                }
                return Ok(
                    self.each(&[&vector, &[length]], |this, v| this.to.ins().fdiv(v[0], v[1]))
                );
            }
            Math::Cross => {
                let (x, y) = (&all[0], &all[1]);
                return Ok([(1, 2), (2, 0), (0, 1)]
                    .map(|(one, two)| {
                        let (left, right) = (
                            self.to.ins().fmul(x[one], y[two]),
                            self.to.ins().fmul(x[two], y[one]),
                        );
                        self.to.ins().fsub(left, right)
                    })
                    .to_vec());
            }
            Math::Reflect => {
                let along = self.dot(kind, &all[0], &all[1]);
                let twice = self.to.ins().fadd(along, along);
                return Ok(self.each(&[&all[0], &all[1], &[twice]], |this, v| {
                    let part = this.to.ins().fmul(v[1], v[2]);
                    this.to.ins().fsub(v[0], part)
                }));
            }
            Math::Modf => {
                let whole = self.each(&[&all[0]], |this, v| this.to.ins().trunc(v[0]));
                let mut both =
                    self.each(&[&all[0], &whole], |this, v| this.to.ins().fsub(v[0], v[1]));
                both.extend(whole);
                return Ok(both);
            }
            _ => {}
        }
        let known = match fun {
            Math::Abs
            | Math::Min
            | Math::Max
            | Math::Clamp
            | Math::Sign
            | Math::Fma
            | Math::Mix
            | Math::Step
            | Math::SmoothStep
            | Math::Saturate
            | Math::Radians
            | Math::Degrees
            | Math::Ceil
            | Math::Floor
            | Math::Round
            | Math::Fract
            | Math::Trunc
            | Math::Sqrt
            | Math::InverseSqrt => true,
            Math::CountTrailingZeros
            | Math::CountLeadingZeros
            | Math::CountOneBits
            | Math::ReverseBits
            | Math::ExtractBits
            | Math::InsertBits
            | Math::FirstTrailingBit
            | Math::FirstLeadingBit => !float,
            _ => false,
        };
        if !known {
            return not_here(format_args!("{fun:?}"));
        }
        let lists: Vec<&[Value]> = all.iter().map(Vec::as_slice).collect();
        Ok(self.each(&lists, |this, v| {
            let x = v[0];
            match fun {
                Math::Abs if float => this.to.ins().fabs(x),
                Math::Abs if kind == ScalarKind::Sint => this.to.ins().iabs(x),
                Math::Abs => x,
                Math::Min => this.choose(kind, true, x, v[1]),
                Math::Max => this.choose(kind, false, x, v[1]),
                Math::Clamp => {
                    let x = this.choose(kind, false, x, v[1]);
                    this.choose(kind, true, x, v[2])
                }
                Math::Saturate => this.saturate(own, x),
                Math::Sign => {
                    let zero = this.number(own, 0);
                    let more = this.binary(Binary::Greater, kind, x, zero);
                    let less = this.binary(Binary::Less, kind, x, zero);
                    let (one, minus) = if float {
                        (this.float(own, 1.0), this.float(own, -1.0))
                    } else {
                        (this.number(own, 1), this.number(own, u64::MAX >> (64 - bits)))
                    };
                    let rest = this.to.ins().select(less, minus, x);
                    this.to.ins().select(more, one, rest)
                }
                Math::Fma if this.fused => this.to.ins().fma(x, v[1], v[2]),
                Math::Fma => {
                    let part = this.to.ins().fmul(x, v[1]);
                    this.to.ins().fadd(part, v[2])
                }
                Math::Mix => {
                    let one = this.float(own, 1.0);
                    let rest = this.to.ins().fsub(one, v[2]);
                    let (left, right) =
                        (this.to.ins().fmul(x, rest), this.to.ins().fmul(v[1], v[2]));
                    this.to.ins().fadd(left, right)
                }
                Math::Step => {
                    let (one, zero) = (this.float(own, 1.0), this.float(own, 0.0));
                    let past = this.to.ins().fcmp(FloatCC::LessThanOrEqual, x, v[1]);
                    this.to.ins().select(past, one, zero)
                }
                Math::SmoothStep => {
                    let (part, all) = (this.to.ins().fsub(v[2], x), this.to.ins().fsub(v[1], x));
                    let part = this.to.ins().fdiv(part, all);
                    let part = this.saturate(own, part);
                    let (two, three) = (this.float(own, 2.0), this.float(own, 3.0));
                    let twice = this.to.ins().fmul(two, part);
                    let rest = this.to.ins().fsub(three, twice);
                    let square = this.to.ins().fmul(part, part);
                    this.to.ins().fmul(square, rest)
                }
                Math::Radians | Math::Degrees => {
                    let turn =
                        if fun == Math::Radians { 1f64.to_radians() } else { 1f64.to_degrees() };
                    let bits =
                        if own == F32 { (turn as f32).to_bits().into() } else { turn.to_bits() };
                    let turn = this.number(own, bits);
                    this.to.ins().fmul(x, turn)
                }
                Math::Ceil => this.to.ins().ceil(x),
                Math::Floor => this.to.ins().floor(x),
                Math::Round => this.to.ins().nearest(x),
                Math::Trunc => this.to.ins().trunc(x),
                Math::Fract => {
                    let whole = this.to.ins().floor(x);
                    this.to.ins().fsub(x, whole)
                }
                Math::Sqrt => this.to.ins().sqrt(x),
                Math::InverseSqrt => {
                    let (one, root) = (this.float(own, 1.0), this.to.ins().sqrt(x));
                    this.to.ins().fdiv(one, root)
                }
                Math::CountTrailingZeros => this.to.ins().ctz(x),
                Math::CountLeadingZeros => this.to.ins().clz(x),
                Math::CountOneBits => this.to.ins().popcnt(x),
                Math::ReverseBits => this.to.ins().bitrev(x),
                Math::FirstTrailingBit | Math::FirstLeadingBit => {
                    let none = this.number(own, u64::MAX >> (64 - bits));
                    let (from, at) = if fun == Math::FirstTrailingBit {
                        (x, this.to.ins().ctz(x))
                    } else {
                        // Of a negative number, the first that is not the sign.
                        let last = this.number(I32, bits - 1);
                        let from = if kind == ScalarKind::Sint {
                            let sign = this.to.ins().sshr(x, last);
                            this.to.ins().bxor(x, sign)
                        } else {
                            x
                        };
                        let zeros = this.to.ins().clz(from);
                        let last = this.number(own, bits - 1);
                        (from, this.to.ins().isub(last, zeros))
                    };
                    let zero = this.is_zero(from);
                    this.to.ins().select(zero, none, at)
                }
                Math::ExtractBits => {
                    let (offset, count) = this.field(bits, v[1], v[2]);
                    let whole = this.number(I32, bits);
                    let end = this.to.ins().iadd(offset, count);
                    let (left, right) =
                        (this.to.ins().isub(whole, end), this.to.ins().isub(whole, count));
                    let high = this.to.ins().ishl(x, left);
                    let part = if kind == ScalarKind::Sint {
                        this.to.ins().sshr(high, right)
                    } else {
                        this.to.ins().ushr(high, right)
                    };
                    // A shift of all the bits is one of none.
                    let (none, zero) = (this.is_zero(count), this.number(own, 0));
                    this.to.ins().select(none, zero, part)
                }
                Math::InsertBits => {
                    let (offset, count) = this.field(bits, v[2], v[3]);
                    let (whole, ones) =
                        (this.number(I32, bits), this.number(own, u64::MAX >> (64 - bits)));
                    let right = this.to.ins().isub(whole, count);
                    let mask = this.to.ins().ushr(ones, right);
                    let mask = this.to.ins().ishl(mask, offset);
                    let (new, rest) = (this.to.ins().ishl(v[1], offset), this.to.ins().bnot(mask));
                    let (new, old) = (this.to.ins().band(new, mask), this.to.ins().band(x, rest));
                    let both = this.to.ins().bor(new, old);
                    let none = this.is_zero(count);
                    this.to.ins().select(none, x, both)
                }
                _ => unreachable!("it was looked at above"),
            }
        }))
    }

    fn saturate(&mut self, own: Type, x: Value) -> Value {
        let (zero, one) = (self.float(own, 0.0), self.float(own, 1.0));
        let x = self.choose(ScalarKind::Float, false, x, zero);
        self.choose(ScalarKind::Float, true, x, one)
    }

    /// The place and the size of some bits, inside of those that there are.
    fn field(&mut self, bits: u64, offset: Value, count: Value) -> (Value, Value) {
        let whole = self.number(I32, bits);
        let offset = self.to.ins().umin(offset, whole);
        let rest = self.to.ins().isub(whole, offset);
        (offset, self.to.ins().umin(count, rest))
    }
}
