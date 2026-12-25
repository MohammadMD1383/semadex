//! semadex: what reaches each `throw` and `return` of a method, without its source.
//!
//! The instructions run on sets of origins instead of values: a constant, a parameter, a call.
//! Copies through variables and casts keep them. Nothing is said about whether a branch is
//! possible, nor about what happens in other methods.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use classfile::{
    code::{Code, CodeClass, CodeMethod},
    signature,
};

use crate::{
    bytecode::{decode, Insn, Op},
    Fail,
};

/// Where a value comes from. Numbers are places in the constant pool.
#[derive(Debug, Clone, PartialEq)]
pub enum Origin {
    Unknown,
    This,
    /// The number of the parameter, from 0.
    Parameter(usize),
    /// The class that the handler catches; `None` is a `finally`.
    Caught(Option<String>),
    Null,
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Constant(u16),
    New(u16),
    /// The code of the element's type.
    NewPrimitives(u8),
    /// The class of the elements.
    NewObjects(u16),
    /// The class of the array.
    NewArrays(u16),
    Field(u16),
    Call(u16),
    /// A lambda, or text joined with `+`.
    Dynamic(u16),
    Element,
    /// By an operator or instruction of this name.
    Computed(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Value {
    pub origin: Origin,
    /// The class of the last cast on the way.
    pub cast: Option<u16>,
    pub line: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Exit {
    /// Otherwise it returns.
    pub throws: bool,
    pub line: Option<u16>,
    /// In the order of the code. Empty where nothing is returned.
    pub values: Vec<Value>,
}

/// A `try` and one of its handlers.
#[derive(Debug, Clone, PartialEq)]
pub struct Handler {
    pub class: Option<String>,
    pub from: Option<u16>,
    pub to: Option<u16>,
    pub at: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Flow {
    pub exits: Vec<Exit>,
    pub handlers: Vec<Handler>,
}

/// So many origins say nothing any more.
const MOST: usize = 48;
/// How many instructions are run at most, for methods that never settle.
const STEPS: usize = 4_000_000;

/// Places in `Run::origins`, in order.
type Origins = Vec<usize>;

#[derive(Debug, Clone, PartialEq)]
struct Slot {
    wide: bool,
    from: Origins,
}

const UNKNOWN: usize = 0;

fn slot(wide: bool, from: usize) -> Slot {
    let from = vec![from];
    Slot { wide, from }
}

impl Slot {
    /// Whether there was something new.
    fn merge(&mut self, other: &Slot) -> bool {
        let all: BTreeSet<usize> = self.from.iter().chain(&other.from).copied().collect();
        let all: Origins = match all.len() > MOST {
            true => vec![UNKNOWN],
            false => all.into_iter().collect(),
        };
        let new = all != self.from && self.from != [UNKNOWN];
        if new {
            self.from = all;
        }
        new
    }
}

#[derive(Debug, Clone, PartialEq)]
struct State {
    stack: Vec<Slot>,
    locals: Vec<Slot>,
}

struct Run<'a> {
    class: &'a CodeClass,
    code: &'a Code,
    /// With the place in the code, to sort them; what is there from the start is below 0.
    origins: Vec<(i64, Value)>,
    known: HashMap<(i64, Option<u16>), usize>,
    states: BTreeMap<u32, State>,
    todo: BTreeSet<u32>,
}

pub fn flow(class: &CodeClass, method: &CodeMethod) -> Result<Flow, Fail> {
    let Some(code) = &method.code else {
        return Ok(Flow::default());
    };
    let insns = decode(&code.bytecode)?;
    let mut run = Run {
        class,
        code,
        origins: Vec::new(),
        known: HashMap::new(),
        states: BTreeMap::new(),
        todo: BTreeSet::new(),
    };
    run.origin(i64::MIN, Origin::Unknown);
    let start = run.start(method)?;
    run.reach(0, start);
    let exits = run.all(&insns)?;
    let mut handlers = Vec::new();
    for e in &code.exception_table {
        let last = insns.iter().rev().find(|i| i.pc < u32::from(e.end));
        let h = Handler {
            class: e.catch_type.clone(),
            from: run.line(e.start.into()),
            to: last.and_then(|i| run.line(i.pc)),
            at: run.line(e.handler.into()),
        };
        if !handlers.contains(&h) {
            handlers.push(h);
        }
    }
    Ok(Flow { exits, handlers })
}

impl Run<'_> {
    fn line(&self, pc: u32) -> Option<u16> {
        let lines = self.code.line_numbers.iter();
        let before = lines.filter(|(at, _)| u32::from(*at) <= pc);
        before.max_by_key(|(at, _)| *at).map(|(_, line)| *line)
    }

    fn origin(&mut self, at: i64, origin: Origin) -> usize {
        if let Some(i) = self.known.get(&(at, None)) {
            return *i;
        }
        let line = u32::try_from(at).ok().and_then(|pc| self.line(pc));
        let cast = None;
        self.origins.push((at, Value { origin, cast, line }));
        self.known.insert((at, None), self.origins.len() - 1);
        self.origins.len() - 1
    }

    fn cast(&mut self, s: &mut Slot, class: u16) {
        for i in &mut s.from {
            let (at, value) = self.origins[*i].clone();
            let next = self.origins.len();
            let known = *self.known.entry((at, Some(class))).or_insert(next);
            if known == next {
                let cast = Some(class);
                self.origins.push((at, Value { cast, ..value }));
            }
            *i = known;
        }
        s.from.sort_unstable();
        s.from.dedup();
    }

    /// The parameters in their variables.
    fn start(&mut self, method: &CodeMethod) -> Result<State, Fail> {
        let signature = signature::parse_method_sig(&method.descriptor);
        let params = signature.ok_or(Fail("方法描述符不合法"))?.params;
        let mut locals = Vec::new();
        if !method.is_static() {
            locals.push(slot(false, self.origin(-1000, Origin::This)));
        }
        for (i, ty) in params.iter().enumerate() {
            let from = self.origin(-999 + i as i64, Origin::Parameter(i));
            locals.push(slot(is_wide(ty), from));
            if is_wide(ty) {
                locals.push(slot(false, UNKNOWN));
            }
        }
        let count = locals.len().max(self.code.max_locals.into());
        locals.resize(count, slot(false, UNKNOWN));
        let stack = Vec::new();
        Ok(State { stack, locals })
    }

    fn reach(&mut self, pc: u32, state: State) {
        let Some(known) = self.states.get_mut(&pc) else {
            self.states.insert(pc, state);
            self.todo.insert(pc);
            return;
        };
        let both = |a: &mut Vec<Slot>, b: &[Slot]| {
            let mut new = false;
            for (a, b) in a.iter_mut().zip(b) {
                new |= a.merge(b);
            }
            new
        };
        let new = both(&mut known.stack, &state.stack) | both(&mut known.locals, &state.locals);
        if new {
            self.todo.insert(pc);
        }
    }

    fn all(&mut self, insns: &[Insn]) -> Result<Vec<Exit>, Fail> {
        let code = self.code;
        let mut leaders: BTreeSet<u32> = insns.iter().flat_map(Insn::targets).collect();
        leaders.extend(code.exception_table.iter().map(|e| u32::from(e.handler)));
        let mut exits: BTreeMap<u32, Exit> = BTreeMap::new();
        let mut steps = 0;
        while let Some(pc) = self.todo.pop_first() {
            let mut state = self.states[&pc].clone();
            let at = insns.binary_search_by_key(&pc, |i| i.pc);
            let at = at.map_err(|_| Fail("跳转目标越界"))?;
            let mut stored = true;
            for insn in &insns[at..] {
                steps += 1;
                if steps > STEPS {
                    return Err(Fail("超出工作量上限"));
                }
                if insn.pc != pc && leaders.contains(&insn.pc) {
                    self.reach(insn.pc, state);
                    break;
                }
                for e in &code.exception_table {
                    let within = (u32::from(e.start)..u32::from(e.end)).contains(&insn.pc);
                    if within && (stored || u32::from(e.start) == insn.pc) {
                        let origin = Origin::Caught(e.catch_type.clone());
                        let caught = self.origin(caught_at(e.handler, &e.catch_type), origin);
                        let locals = state.locals.clone();
                        let stack = vec![slot(false, caught)];
                        self.reach(e.handler.into(), State { stack, locals });
                    }
                }
                stored = matches!(insn.op, Op::Store(..) | Op::Iinc(..));
                if let Op::AThrow | Op::Return(_) = insn.op {
                    let top = match insn.op {
                        Op::Return(None) => None,
                        _ => Some(state.stack.last().ok_or(EMPTY)?),
                    };
                    let mut from = top.map_or(Vec::new(), |s| s.from.clone());
                    from.sort_by_key(|i| self.origins[*i].0);
                    let values = from.into_iter().map(|i| self.origins[i].1.clone());
                    let exit = Exit {
                        throws: insn.op == Op::AThrow,
                        line: self.line(insn.pc),
                        values: values.collect(),
                    };
                    exits.insert(insn.pc, exit);
                    break;
                }
                self.step(insn, &mut state)?;
                for target in insn.targets() {
                    self.reach(target, state.clone());
                }
                if insn.ends_flow() {
                    break;
                }
            }
        }
        Ok(exits.into_values().collect())
    }

    fn step(&mut self, insn: &Insn, state: &mut State) -> Result<(), Fail> {
        let pc = i64::from(insn.pc);
        let stack = &mut state.stack;
        let mut pop = |n: usize| match stack.len().checked_sub(n) {
            Some(rest) => Ok(stack.split_off(rest)),
            None => Err(EMPTY),
        };
        let (wide, origin) = match &insn.op {
            Op::Nop | Op::Goto(_) => return Ok(()),
            Op::Jsr | Op::Ret => return Err(Fail("不支持 jsr/ret")),
            Op::Pop | Op::If(..) | Op::IfNull(..) | Op::Switch { .. } => return pop(1).map(drop),
            Op::MonitorEnter | Op::MonitorExit | Op::PutStatic(_) => return pop(1).map(drop),
            Op::IfCmp(..) | Op::IfACmp(..) | Op::PutField(_) => return pop(2).map(drop),
            Op::ArrayStore(_) => return pop(3).map(drop),
            Op::Return(_) | Op::AThrow => return Ok(()),
            Op::Pop2 => {
                let top = pop(1)?;
                return if top[0].wide {
                    Ok(())
                } else {
                    pop(1).map(drop)
                };
            }
            Op::Load(_, n) => {
                let local = state.locals.get(usize::from(*n)).ok_or(EMPTY)?;
                state.stack.push(local.clone());
                return Ok(());
            }
            Op::Store(_, n) => {
                let value = pop(1)?.remove(0);
                *state.locals.get_mut(usize::from(*n)).ok_or(EMPTY)? = value;
                return Ok(());
            }
            Op::Iinc(n, _) => {
                let value = slot(false, self.origin(pc, Origin::Computed("+")));
                *state.locals.get_mut(usize::from(*n)).ok_or(EMPTY)? = value;
                return Ok(());
            }
            Op::Swap => {
                let mut two = pop(2)?;
                two.reverse();
                stack.extend(two);
                return Ok(());
            }
            Op::Dup => return copy(stack, false, 0),
            Op::DupX1 => return copy(stack, false, 1),
            Op::DupX2 => return copy(stack, false, 2),
            Op::Dup2 => return copy(stack, true, 0),
            Op::Dup2X1 => return copy(stack, true, 1),
            Op::Dup2X2 => return copy(stack, true, 2),
            Op::CheckCast(class) => {
                let mut value = pop(1)?.remove(0);
                self.cast(&mut value, *class);
                state.stack.push(value);
                return Ok(());
            }
            Op::AConstNull => (false, Origin::Null),
            Op::IConst(n) => (false, Origin::Int(*n)),
            Op::LConst(n) => (true, Origin::Long(*n)),
            Op::FConst(n) => (false, Origin::Float(*n)),
            Op::DConst(n) => (true, Origin::Double(*n)),
            Op::Ldc(i) => {
                use classfile::code::Constant::*;
                let wide = match self.class.pool.get(*i) {
                    Some(Long(_) | Double(_)) => true,
                    Some(Dynamic(..)) => {
                        let desc = self.class.pool.dynamic(*i).map(|(.., desc)| desc);
                        matches!(desc, Some("J" | "D"))
                    }
                    _ => false,
                };
                (wide, Origin::Constant(*i))
            }
            Op::ArrayLoad(kind) => {
                pop(2)?;
                (kind.kind().is_wide(), Origin::Element)
            }
            Op::Arith(kind, op) => {
                use crate::bytecode::Arith::*;
                pop(2)?;
                let sign = match op {
                    Add => "+",
                    Sub => "-",
                    Mul => "*",
                    Div => "/",
                    Rem => "%",
                    Shl => "<<",
                    Shr => ">>",
                    Ushr => ">>>",
                    And => "&",
                    Or => "|",
                    Xor => "^",
                };
                (kind.is_wide(), Origin::Computed(sign))
            }
            Op::Neg(kind) => {
                pop(1)?;
                (kind.is_wide(), Origin::Computed("-"))
            }
            Op::Convert(_, to) => {
                use crate::bytecode::Prim::*;
                pop(1)?;
                (matches!(to, Long | Double), Origin::Computed("conversion"))
            }
            Op::Compare(_) => {
                pop(2)?;
                (false, Origin::Computed("comparison"))
            }
            Op::InstanceOf(_) => {
                pop(1)?;
                (false, Origin::Computed("instanceof"))
            }
            Op::ArrayLength => {
                pop(1)?;
                (false, Origin::Computed("length"))
            }
            Op::New(class) => (false, Origin::New(*class)),
            Op::NewPrimArray(ty) => {
                pop(1)?;
                (false, Origin::NewPrimitives(*ty))
            }
            Op::ANewArray(class) => {
                pop(1)?;
                (false, Origin::NewObjects(*class))
            }
            Op::MultiANewArray(class, dimensions) => {
                pop(usize::from(*dimensions))?;
                (false, Origin::NewArrays(*class))
            }
            Op::GetStatic(i) | Op::GetField(i) => {
                if let Op::GetField(_) = insn.op {
                    pop(1)?;
                }
                let field = self.class.pool.member(*i).ok_or(BROKEN)?;
                (matches!(&*field.descriptor, "J" | "D"), Origin::Field(*i))
            }
            Op::Invoke(..) | Op::InvokeDynamic(_) => {
                let pool = &self.class.pool;
                let (desc, on, origin) = match insn.op {
                    Op::Invoke(kind, i) => {
                        let on = usize::from(kind != crate::bytecode::InvokeKind::Static);
                        let member = pool.member(i).ok_or(BROKEN)?;
                        (member.descriptor, on, Origin::Call(i))
                    }
                    Op::InvokeDynamic(i) => {
                        let (.., desc) = pool.dynamic(i).ok_or(BROKEN)?;
                        (desc.to_owned(), 0, Origin::Dynamic(i))
                    }
                    _ => return Err(BROKEN),
                };
                let sig = signature::parse_method_sig(&desc).ok_or(BROKEN)?;
                pop(sig.params.len() + on)?;
                let Some(ret) = sig.ret else { return Ok(()) };
                (is_wide(&ret), origin)
            }
        };
        let from = self.origin(pc, origin);
        state.stack.push(slot(wide, from));
        Ok(())
    }
}

const EMPTY: Fail = Fail("操作数栈为空");
const BROKEN: Fail = Fail("常量池引用不合法");

/// Two handlers can share their code, for `catch (A | B e)`.
fn caught_at(handler: u16, class: &Option<String>) -> i64 {
    let name = class.as_deref().unwrap_or("");
    let hash = name
        .bytes()
        .fold(7_i64, |h, b| (h * 31 + i64::from(b)) % 1_000_003);
    -(1_000_000 + i64::from(u16::MAX - handler) * 1_000_003 + hash)
}

fn is_wide(ty: &signature::JType) -> bool {
    use signature::{BaseType, JType};
    matches!(ty, JType::Base(BaseType::Long | BaseType::Double))
}

/// `dup` and its variants: the top is put again below `under` more words.
fn copy(stack: &mut Vec<Slot>, two: bool, under: usize) -> Result<(), Fail> {
    // One long value is two words.
    let take = |stack: &mut Vec<Slot>, words: usize| {
        let mut out = Vec::new();
        let mut left = words;
        while left > 0 {
            let s = stack.pop().ok_or(EMPTY)?;
            left = left.saturating_sub(if s.wide { 2 } else { 1 });
            out.insert(0, s);
        }
        Ok(out)
    };
    let top = take(stack, if two { 2 } else { 1 })?;
    let below = take(stack, under)?;
    stack.extend(top.iter().cloned().chain(below).chain(top.iter().cloned()));
    Ok(())
}
