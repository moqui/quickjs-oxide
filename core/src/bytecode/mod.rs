//! Register bytecode: fixed-width instructions, code units and the store that
//! owns them.
//!
//! A code unit is built once by the lowering, checked once by
//! [`validate`](validate::validate) when it is published, and then run
//! without any decoding: the main loop matches on the typed [`Opcode`] and
//! indexes registers with plain `[]`. Units published before the program
//! runs live in the [`CodeStore`] for the runtime's lifetime; units compiled
//! at run time live in the heap, which frees each once no function, frame
//! or job reaches it.

pub mod builder;
pub(crate) mod call_plan;
pub mod disasm;
pub mod image;
pub mod opcode;
#[cfg(feature = "static-code")]
mod static_code;
pub mod validate;

use alloc::{boxed::Box, rc::Rc, string::String, sync::Arc, vec, vec::Vec};
use core::fmt;

pub use self::builder::CodeBuilder;
pub use self::disasm::disassemble;
pub use self::opcode::{Format, Opcode};
#[cfg(feature = "static-code")]
pub use self::static_code::Instructions;
pub use self::validate::{ValidateError, ValidateErrorKind};
use crate::heap::HeapError;
use crate::heap::atom::PropertyKey;

/// Owned instruction storage, shared by the runtimes that loaded one code
/// image. With `static-code`, the same field also accepts read-only
/// instruction slices.
#[cfg(not(feature = "static-code"))]
pub type Instructions = Arc<[Insn]>;

/// `items` for sharing; an empty table allocates nothing.
fn shared<T>(items: Vec<T>) -> Arc<[T]>
where
    Arc<[T]>: Default,
{
    if items.is_empty() {
        Default::default()
    } else {
        items.into()
    }
}

/// `text` for sharing; an empty one allocates nothing.
fn shared_str(text: String) -> Arc<str> {
    if text.is_empty() {
        Default::default()
    } else {
        text.into()
    }
}

/// One register instruction. `a`, `b`, `c` are register operands or small
/// counts; `imm` is a constant index, an absolute jump target, a key's bits,
/// a scope slot or an `i32` literal, as the opcode's [`Format`] says.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub op: Opcode,
    pub a: u8,
    pub b: u8,
    pub c: u8,
    pub imm: u32,
}

const _: () = assert!(size_of::<Insn>() == 8);

/// Register operands address a 256-register window; registers above it are
/// reached through `LoadWide` and `StoreWide`.
pub const WINDOW: u32 = 256;

impl Insn {
    #[inline]
    pub const fn new(op: Opcode, a: u8, b: u8, c: u8, imm: u32) -> Insn {
        Insn { op, a, b, c, imm }
    }

    /// The `imm` field read as an `i32` literal.
    #[inline]
    pub const fn int(self) -> i32 {
        self.imm as i32
    }

    /// The `i16` literal of an [`Format::AShortJump`] instruction.
    #[inline]
    pub const fn short(self) -> i16 {
        (self.b as u16 | (self.c as u16) << 8) as i16
    }

    /// Whether `imm` names a property key.
    #[inline]
    pub const fn has_key(self) -> bool {
        matches!(self.op.format(), Format::Key | Format::AKey | Format::ABKey)
    }

    /// The `imm` field of a resolved instruction
    /// ([`CodeUnit::instruction`]) read as a property key. A stored one holds
    /// an index instead ([`CodeUnit::key`]).
    #[inline]
    pub const fn key(self) -> PropertyKey {
        PropertyKey::from_raw(self.imm)
    }

    /// The cache site of an instruction that has one: `c` for `GetField` and
    /// `SetField`, `b | c << 8` for the global forms, `imm` for `New`. An index
    /// into the unit's entries of the [`IcStore`](crate::vm::ic::IcStore).
    #[inline]
    pub const fn site(self) -> Option<u32> {
        match self.op {
            Opcode::GetField | Opcode::SetField | Opcode::NewObjectLit => Some(self.c as u32),
            Opcode::GetGlobal | Opcode::GetGlobalOrUndefined | Opcode::SetGlobal => {
                Some(self.b as u32 | (self.c as u32) << 8)
            }
            Opcode::New => Some(self.imm),
            _ => None,
        }
    }

    /// Whether `imm` is a jump target.
    #[inline]
    pub const fn has_target(self) -> bool {
        matches!(
            self.op.format(),
            Format::Jump | Format::AJump | Format::ABJump | Format::AShortJump
        )
    }
}

impl fmt::Debug for Insn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} a={} b={} c={} imm={:#x}",
            self.op.name(),
            self.a,
            self.b,
            self.c,
            self.imm
        )
    }
}

/// Index of a [`CodeUnit`] in the [`CodeStore`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CodeUnitId(pub(crate) u32);

impl CodeUnitId {
    #[inline]
    pub const fn index(self) -> u32 {
        self.0
    }
}

impl fmt::Debug for CodeUnitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CodeUnitId({})", self.0)
    }
}

/// An exception handler: a throw at an instruction in `start..end` stores the
/// thrown value in `register` (the temporary at the handler's stack depth)
/// and continues at `target`. Entries are ordered innermost first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handler {
    pub start: u32,
    pub end: u32,
    pub target: u32,
    pub register: u16,
}

pub mod flags {
    /// Strict-mode code: `this` is not coerced.
    pub const STRICT: u16 = 1 << 0;
    /// The function may be called with `new`.
    pub const CONSTRUCTOR: u16 = 1 << 1;
    /// An arrow function: `this` is lexical, never a constructor.
    pub const ARROW: u16 = 1 << 2;
    /// A script body.
    pub const SCRIPT: u16 = 1 << 3;
    /// The function reads its actual arguments past its parameters
    /// (`arguments` or a rest parameter): entering it keeps the extra
    /// arguments above its registers.
    pub const ARGUMENTS: u16 = 1 << 4;
    /// The function reads `new.target`: its first local, right after the
    /// parameters, receives it when it is entered by a construction.
    pub const NEW_TARGET: u16 = 1 << 5;
    /// A class constructor: calling it without `new` throws.
    pub const CLASS_CONSTRUCTOR: u16 = 1 << 6;
    /// A derived class constructor: no receiver is created; `this` is bound
    /// by `super()`.
    pub const DERIVED: u16 = 1 << 7;
    /// A generator function.
    pub const GENERATOR: u16 = 1 << 8;
    /// An async function (with `GENERATOR`, an async generator).
    pub const ASYNC: u16 = 1 << 9;
    /// `MakeClosure` gives the function a `prototype` object (an ordinary
    /// function or a generator; class constructors get theirs from
    /// `MakeClass`).
    pub const PROTOTYPE: u16 = 1 << 10;
    /// Module code.
    pub const MODULE: u16 = 1 << 11;
    /// A class field or static initializer that brands its receiver with its
    /// home object's private-method brand before it runs.
    pub const BRAND: u16 = 1 << 12;
    /// The root of `eval` code: `import()` in it resolves against the code
    /// that called `eval`.
    pub const EVAL: u16 = 1 << 13;
}

/// Where a closure created by `MakeClosure` gets one captured cell, read in
/// the frame that runs the `MakeClosure`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    /// A slot with no cell (a global the closure reads by name).
    None,
    /// The cell in this register of the creating frame.
    Register(u16),
    /// The creating function's own capture at this index.
    Outer(u16),
    /// The cell in this slot of the creating frame's spill scope (a local
    /// past the register window).
    Slot(u16),
}

/// [`CodeUnit::spill_register`] of a unit without a spill scope.
pub const NO_SPILL: u16 = u16::MAX;

/// Tables needed by the exception paths, diagnostics and dynamic code.
/// A stripped function can keep its name without allocating any of these.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnitMetadata {
    pub handlers: Box<[Handler]>,
    /// The script or module the function belongs to, for `import()`.
    pub filename: Option<Arc<str>>,
    /// Where the instructions came from, sorted by `pc`: each entry holds
    /// for its instruction and the ones after it up to the next. Empty when
    /// the producer recorded none.
    pub positions: Box<[SourcePosition]>,
    /// The one-based line and column of the function's definition, for
    /// `Function.prototype.lineNumber` and `columnNumber`.
    pub definition: Option<(u32, u32)>,
    /// The function's source text, for `Function.prototype.toString`, in
    /// WTF-8 (a lone surrogate of `Function` constructor source is kept as
    /// its three-byte form, as QuickJS's `JS_ToCStringLen2` keeps it).
    pub source: Option<Box<[u8]>>,
    /// Sorted indices of the calls written as a direct `eval`, which runs as
    /// indirect eval: a backtrace lists no native frame for them, as QuickJS's
    /// direct eval has none.
    pub direct_eval_sites: Box<[u32]>,
}

/// A one-based source line and column, from instruction `pc` on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourcePosition {
    pub pc: u32,
    pub line: u32,
    pub column: u32,
}

impl UnitMetadata {
    fn into_optional(self) -> Option<Arc<Self>> {
        (!self.handlers.is_empty()
            || self.filename.is_some()
            || !self.positions.is_empty()
            || self.definition.is_some()
            || self.source.is_some()
            || !self.direct_eval_sites.is_empty())
        .then(|| Arc::new(self))
    }

    pub(crate) fn bytes(&self) -> usize {
        size_of::<Self>()
            + core::mem::size_of_val(&*self.handlers)
            + core::mem::size_of_val(&*self.positions)
            + self.source.as_ref().map_or(0, |source| source.len())
            + core::mem::size_of_val(&*self.direct_eval_sites)
    }
}

/// The compiled form of one function.
///
/// The register window of a frame is laid out as: register 0 is `this`, then
/// `parameter_count` parameters, then `local_count` locals, then the operand
/// temporaries up to `register_count`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeUnit {
    /// The instructions as they are stored; a key operand is an index into
    /// [`CodeUnit::keys`] ([`Self::instruction`] gives resolved keys). They
    /// name nothing of the runtime, so every runtime that loaded the unit
    /// from one code image shares them (one hop from the unit, as the loop
    /// reads them at every frame entry).
    pub code: Instructions,
    pub register_count: u16,
    pub parameter_count: u16,
    pub local_count: u16,
    pub flags: u16,
    /// Distinct `this.x =` names in a constructor body: the slots `New`
    /// reserves on the receiver.
    pub this_slots: u16,
    /// The length of the constant table attached on the heap.
    pub constant_count: u32,
    /// The register holding the frame's spill scope, or [`NO_SPILL`]: a
    /// function with more locals than the register window holds keeps the
    /// rest in the slots of one scope object, created by `NewSpill`.
    pub spill_register: u16,
    /// The slots of the spill scope.
    pub spill_slots: u16,
    /// A published unit can be borrowed across heap calls. Only the cache
    /// allocator changes this offset, once, after reserving the full range.
    pub(crate) ic_base: core::cell::Cell<u32>,
    /// Cache sites, numbered by [`CodeBuilder::finish`](builder::CodeBuilder::finish).
    pub ic_count: u32,
    /// Inner functions, by `MakeClosure` index. Published before the unit.
    pub children: Box<[CodeUnitId]>,
    /// The cells a closure over this unit captures, from the frame that
    /// creates it; `LoadCaptured` indexes them.
    pub captures: Arc<[Capture]>,
    /// The name for diagnostics, also present in stripped images. It can
    /// differ from the inferred name of the function object.
    pub debug_name: Arc<str>,
    /// The function's `name` (an atom), or `None` for `""`.
    pub name_atom: Option<crate::value::StringId>,
    /// The function's `length`.
    pub length: u16,
    /// The atoms a dynamic unit keeps alive ([`CodeUnit::key_atoms`]), set
    /// when it is published; empty for a static unit, whose atoms are
    /// pinned. On the unit and not in the metadata, which runtimes share.
    pub(crate) atoms: Box<[crate::value::StringId]>,
    /// The property keys the instructions name: an instruction of a key
    /// format holds an index into this table in `imm` ([`CodeUnit::key`]),
    /// so the instructions name nothing of the runtime. A unit loaded from a
    /// code image shares the image's table when its keys are the process's
    /// shared atoms ([`crate::image`]'s key tables). Empty for instructions
    /// borrowed from a static image, which index the image's own table.
    pub keys: Arc<[PropertyKey]>,
    /// Absent for a stripped static unit with no handlers or direct eval.
    /// It names nothing of a runtime either: every runtime that loaded the
    /// unit from one code image ([`crate::image`]) shares it.
    pub(crate) metadata: Option<Arc<UnitMetadata>>,
}

impl CodeUnit {
    /// Access the optional tables without creating them.
    pub fn metadata(&self) -> Option<&UnitMetadata> {
        self.metadata.as_deref()
    }

    /// Create the tables when editing an unpublished unit.
    pub fn metadata_mut(&mut self) -> &mut UnitMetadata {
        Arc::make_mut(self.metadata.get_or_insert_default())
    }

    pub fn handlers(&self) -> &[Handler] {
        self.metadata().map_or(&[], |m| &m.handlers)
    }

    pub fn positions(&self) -> &[SourcePosition] {
        self.metadata().map_or(&[], |m| &m.positions)
    }

    /// The line and column of the last position at or before `pc`.
    pub fn position(&self, pc: u32) -> Option<(u32, u32)> {
        let positions = self.positions();
        let after = positions.partition_point(|entry| entry.pc <= pc);
        let entry = positions[..after].last()?;
        Some((entry.line, entry.column))
    }

    pub fn filename(&self) -> Option<&str> {
        self.metadata()?.filename.as_deref()
    }

    pub fn definition(&self) -> Option<(u32, u32)> {
        self.metadata()?.definition
    }

    pub fn source(&self) -> Option<&[u8]> {
        self.metadata()?.source.as_deref()
    }

    pub fn direct_eval_sites(&self) -> &[u32] {
        self.metadata().map_or(&[], |m| &m.direct_eval_sites)
    }

    pub fn atoms(&self) -> &[crate::value::StringId] {
        &self.atoms
    }

    /// First entry in this runtime's inline-cache store, or `None` while
    /// an image function's cache range is deferred.
    #[inline]
    pub fn ic_base(&self) -> Option<u32> {
        let base = self.ic_base.get();
        (base != u32::MAX).then_some(base)
    }

    /// Every frame has a cache range before it starts executing. Resuming
    /// a frame keeps that range, even after a collection.
    #[inline(always)]
    pub(crate) fn active_ic_base(&self) -> usize {
        debug_assert!(self.ic_base().is_some());
        self.ic_base.get() as usize
    }

    /// The instruction at `pc` with keys resolved in the publishing runtime.
    pub fn instruction(&self, pc: usize) -> Option<Insn> {
        self.code.get(pc).map(|&insn| self.resolve(insn))
    }

    /// All instructions with keys resolved in the publishing runtime.
    pub fn instructions(&self) -> impl ExactSizeIterator<Item = Insn> + '_ {
        self.code.iter().map(|&insn| self.resolve(insn))
    }

    /// `insn` with the key it names, if it names one, in `imm`
    /// ([`Insn::key`]).
    pub(crate) fn resolve(&self, insn: Insn) -> Insn {
        if !insn.has_key() {
            return insn;
        }
        Insn {
            imm: self.key(insn).raw(),
            ..insn
        }
    }

    /// Whether the key operand of `insn` is in range.
    pub(crate) fn holds_key(&self, insn: Insn) -> bool {
        #[cfg(feature = "static-code")]
        if let Some(keys) = self.code.image_keys() {
            return static_code::in_range(insn, keys);
        }
        (insn.imm as usize) < self.keys.len()
    }

    /// The instructions and the key table they index, neither borrowed from
    /// a static image: the unit's own, or a copy of the borrowed ones.
    pub(crate) fn owned_code(&self) -> (Arc<[Insn]>, Arc<[PropertyKey]>) {
        #[cfg(feature = "static-code")]
        let Some(code) = self.code.owned() else {
            let mut code: Vec<Insn> = self.instructions().collect();
            let keys = builder::key_table(&mut code);
            return (code.into(), shared(keys));
        };
        #[cfg(not(feature = "static-code"))]
        let code = &self.code;
        (Arc::clone(code), Arc::clone(&self.keys))
    }

    /// Replaces borrowed instructions by the unit's own copy.
    #[cfg(feature = "static-code")]
    pub(crate) fn own_code(&mut self) {
        if self.code.owned().is_none() {
            let (code, keys) = self.owned_code();
            (self.code, self.keys) = (code.into(), keys);
        }
    }

    /// The first operand temporary, `T(0)`: after the locals, or after the
    /// spill register when the locals do not all fit in the window.
    #[inline]
    pub const fn temp_base(&self) -> u32 {
        if self.spill_register != NO_SPILL {
            self.spill_register as u32 + 1
        } else {
            1 + self.parameter_count as u32 + self.local_count as u32
        }
    }

    #[inline]
    pub const fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

/// Marks a [`CodeUnitId`] of a unit compiled at run time, which the heap
/// owns.
pub(crate) const DYNAMIC: u32 = 1 << 31;

impl CodeUnitId {
    /// Whether the unit was compiled at run time: the heap owns it and
    /// frees it once no bytecode record names it.
    #[inline]
    pub const fn is_dynamic(self) -> bool {
        self.0 & DYNAMIC != 0
    }
}

/// A borrowed code unit: a unit of the [`CodeStore`] for the store's
/// lifetime, or a counted reference to a unit the heap owns, which keeps it
/// alive while the loop runs it across a collection.
pub enum UnitRef<'a> {
    Static(&'a CodeUnit),
    Dynamic(alloc::rc::Rc<CodeUnit>),
}

impl core::ops::Deref for UnitRef<'_> {
    type Target = CodeUnit;

    #[inline(always)]
    fn deref(&self) -> &CodeUnit {
        match self {
            UnitRef::Static(unit) => unit,
            UnitRef::Dynamic(unit) => unit,
        }
    }
}

/// The units that live as long as the runtime: the program's, its modules',
/// and what the embedder compiles without the `transient` option, before
/// the program runs or inside a host function. It lives beside the heap, not
/// in it, so the main loop can hold `&[Insn]` across heap calls; units
/// compiled at run time by `eval` live in the heap
/// ([`DynamicUnits`](crate::heap::code::DynamicUnits)).
///
/// The store only grows, and a unit never moves while anything can borrow
/// it. Publishing takes `&self`, so it is safe while the running loop
/// borrows a unit: a new unit goes in the overflow, chunks of cells that are
/// filled once (chunk `k` holds `FIRST_CHUNK << k`). The loop reads the
/// settled units, a plain vector; [`CodeStore::settle`] moves the overflow
/// into it whenever the store is not shared (between entries), keeping
/// every id.
#[derive(Default)]
pub struct CodeStore {
    units: Vec<StoredUnit>,
    overflow: Overflow,
}

/// A published unit with the short completion planned for it at publication.
pub(crate) struct StoredUnit {
    unit: CodeUnit,
    call: call_plan::CallPlan,
}

impl StoredUnit {
    fn new(unit: CodeUnit) -> Self {
        let call = call_plan::CallPlan::of(&unit);
        StoredUnit { unit, call }
    }
}

/// Units published while the store was shared, in id order after the
/// settled ones: `CHUNKS` chunks of `CHUNK` cells, each filled once.
struct Overflow {
    chunks: [core::cell::OnceCell<Box<[core::cell::OnceCell<StoredUnit>]>>; CHUNKS],
    len: core::cell::Cell<u32>,
}

/// Units per overflow chunk.
const CHUNK: usize = 128;
/// Overflow chunks: the units a runtime can publish while its store is
/// shared before it returns to the top level; past them a host function's
/// code is transient.
const CHUNKS: usize = 256;

impl Default for Overflow {
    fn default() -> Self {
        Overflow {
            chunks: core::array::from_fn(|_| core::cell::OnceCell::new()),
            len: core::cell::Cell::new(0),
        }
    }
}

impl Overflow {
    #[inline]
    fn get(&self, index: usize) -> Option<&StoredUnit> {
        self.chunks
            .get(index / CHUNK)?
            .get()?
            .get(index % CHUNK)?
            .get()
    }
}

impl CodeStore {
    /// Validates `unit` and appends it. Its cache entries are the caller's:
    /// [`Runtime::publish`](crate::Runtime::publish) reserves them.
    pub fn publish(&self, unit: CodeUnit) -> Result<CodeUnitId, ValidateError> {
        validate::validate(&unit, &|id| self.lookup(id))?;
        Ok(self.push(unit).expect("code store overflow"))
    }

    /// Appends a validated unit, to the overflow; `None` when the
    /// overflow is full ([`CodeStore::has_room`]).
    pub(crate) fn push(&self, unit: CodeUnit) -> Option<CodeUnitId> {
        if !self.has_room() {
            return None;
        }
        let index = self.overflow.len.get() as usize;
        let id = (self.units.len() + index) as u32;
        let cells = self.overflow.chunks[index / CHUNK]
            .get_or_init(|| (0..CHUNK).map(|_| core::cell::OnceCell::new()).collect());
        if cells[index % CHUNK].set(StoredUnit::new(unit)).is_err() {
            unreachable!("an overflow cell is filled once");
        }
        self.overflow.len.set(index as u32 + 1);
        Some(CodeUnitId(id))
    }

    /// A store of `units`, for the image decoder.
    pub(crate) fn with_units(units: Vec<StoredUnit>) -> CodeStore {
        CodeStore {
            units,
            overflow: Overflow::default(),
        }
    }

    /// Validates `unit` and appends it to the settled units: for a store no
    /// one else holds.
    pub(crate) fn publish_settled(&mut self, unit: CodeUnit) -> Result<CodeUnitId, ValidateError> {
        validate::validate(&unit, &|id| self.lookup(id))?;
        Ok(self.push_settled(unit))
    }

    /// Makes room for `count` units an image is about to append.
    pub(crate) fn reserve(store: &mut Rc<CodeStore>, count: usize) -> Result<(), HeapError> {
        let Some(store) = Rc::get_mut(store) else {
            return if store.overflow.len.get() as usize + count <= CHUNK * CHUNKS {
                Ok(())
            } else {
                Err(HeapError::OutOfMemory)
            };
        };
        // An empty store is replaced by the image's.
        if store.is_empty() {
            return Ok(());
        }
        store
            .units
            .try_reserve(count)
            .map_err(|_| HeapError::OutOfMemory)
    }

    /// Appends the units of an image's private store, for which
    /// [`CodeStore::reserve`] made room.
    pub(crate) fn append(store: &mut Rc<CodeStore>, mut image: CodeStore) {
        if let Some(store) = Rc::get_mut(store) {
            if store.is_empty() {
                *store = image;
            } else {
                store.units.append(&mut image.units);
            }
            return;
        }
        for stored in image.units {
            store.push(stored.unit).expect("room in the overflow");
        }
    }

    /// Whether [`CodeStore::push`] has room.
    pub(crate) fn has_room(&self) -> bool {
        let overflow = self.overflow.len.get() as usize;
        overflow < CHUNK * CHUNKS && self.units.len() + overflow < DYNAMIC as usize
    }

    /// Appends a validated unit to the settled units, after the overflow
    /// (settled first): a store no one else holds has no bound.
    pub(crate) fn push_settled(&mut self, unit: CodeUnit) -> CodeUnitId {
        self.settle();
        let id = u32::try_from(self.units.len())
            .ok()
            .filter(|&id| id < DYNAMIC)
            .expect("code store overflow");
        self.units.push(StoredUnit::new(unit));
        CodeUnitId(id)
    }

    /// Moves the overflow into the settled units, where the loop reads them
    /// directly. Ids do not change.
    #[inline]
    pub fn settle(&mut self) {
        if self.overflow.len.get() != 0 {
            self.settle_overflow();
        }
    }

    #[cold]
    #[inline(never)]
    fn settle_overflow(&mut self) {
        let overflow = core::mem::take(&mut self.overflow);
        let count = overflow.len.get() as usize;
        self.units.reserve(count);
        for chunk in overflow.chunks {
            let Some(cells) = chunk.into_inner() else {
                break;
            };
            for cell in cells.into_vec() {
                match cell.into_inner() {
                    Some(unit) => self.units.push(unit),
                    None => return,
                }
            }
        }
    }

    /// The unit `id`, if it is a unit of this store.
    #[inline]
    pub fn lookup(&self, id: CodeUnitId) -> Option<&CodeUnit> {
        if id.is_dynamic() {
            return None;
        }
        match self.units.get(id.0 as usize) {
            Some(entry) => Some(&entry.unit),
            None => self
                .overflow
                .get(id.0 as usize - self.units.len())
                .map(|entry| &entry.unit),
        }
    }

    /// The static unit `id`.
    #[inline]
    pub fn get(&self, id: CodeUnitId) -> &CodeUnit {
        debug_assert!(!id.is_dynamic(), "a unit of the code store");
        let index = id.0 as usize;
        if index >= self.units.len() {
            return &self.get_overflow(id).unit;
        }
        &self.units[index].unit
    }

    #[cold]
    #[inline(never)]
    fn get_overflow(&self, id: CodeUnitId) -> &StoredUnit {
        self.overflow
            .get(id.0 as usize - self.units.len())
            .expect("a published unit")
    }

    #[inline]
    pub(crate) fn call_entry(&self, id: CodeUnitId) -> (&CodeUnit, &call_plan::CallPlan) {
        debug_assert!(!id.is_dynamic(), "a static call plan");
        let index = id.0 as usize;
        let entry = match self.units.get(index) {
            Some(entry) => entry,
            None => self.get_overflow(id),
        };
        (&entry.unit, &entry.call)
    }

    pub fn len(&self) -> usize {
        self.units.len() + self.overflow.len.get() as usize
    }

    pub(crate) fn header_bytes(&self) -> usize {
        let chunks = self.overflow.chunks.iter().map_while(|chunk| chunk.get());
        self.units.capacity() * size_of::<StoredUnit>()
            + chunks
                .map(|cells| core::mem::size_of_val(&**cells))
                .sum::<usize>()
    }

    /// Logical instruction bytes executed from static slices. A slice
    /// published twice counts twice, just as in the memory report.
    #[cfg(feature = "static-code")]
    pub fn borrowed_instruction_bytes(&self) -> usize {
        self.units()
            .filter_map(|(_, unit)| unit.code.borrowed())
            .map(core::mem::size_of_val)
            .fold(0, usize::saturating_add)
    }

    /// Every unit with its id, in publication order.
    pub fn units(&self) -> impl Iterator<Item = (CodeUnitId, &CodeUnit)> {
        (0..self.len() as u32).map(|index| (CodeUnitId(index), self.get(CodeUnitId(index))))
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `id` and its descendants in pre-order ([`Units::tree`]).
    pub fn tree(&self, id: CodeUnitId) -> Vec<CodeUnitId> {
        tree(id, |id| &self.get(id).children[..])
    }
}

/// `id` and its descendants in pre-order, as `children` gives them.
fn tree<'a>(id: CodeUnitId, children: impl Fn(CodeUnitId) -> &'a [CodeUnitId]) -> Vec<CodeUnitId> {
    let mut order = Vec::new();
    let mut pending = vec![id];
    while let Some(id) = pending.pop() {
        order.push(id);
        pending.extend(children(id).iter().rev());
    }
    order
}

/// Every unit the runtime holds, static and dynamic, for reading.
#[derive(Clone, Copy)]
pub struct Units<'a> {
    pub(crate) code: &'a CodeStore,
    pub(crate) dynamic: &'a crate::heap::code::DynamicUnits,
}

impl<'a> Units<'a> {
    /// The unit `id`.
    #[inline]
    pub fn get(self, id: CodeUnitId) -> UnitRef<'a> {
        if id.is_dynamic() {
            return UnitRef::Dynamic(self.dynamic.get(id));
        }
        UnitRef::Static(self.code.get(id))
    }

    /// The unit `id`, if it is published.
    pub fn lookup(self, id: CodeUnitId) -> Option<&'a CodeUnit> {
        if id.is_dynamic() {
            return self.dynamic.lookup(id);
        }
        self.code.lookup(id)
    }

    /// `id` and its descendants in pre-order: the order in which
    /// [`Runtime::instantiate`](crate::Runtime::instantiate) takes their
    /// constant tables.
    pub fn tree(self, id: CodeUnitId) -> Vec<CodeUnitId> {
        tree(id, |id| {
            &self.lookup(id).expect("a published unit").children[..]
        })
    }

    /// Every unit with its id: the static ones in publication order, then
    /// the live dynamic ones by slot.
    pub fn all(self) -> impl Iterator<Item = (CodeUnitId, &'a CodeUnit)> {
        self.code.units().chain(self.dynamic.units())
    }
}

impl CodeUnit {
    /// The property key `insn` names (an instruction of a key format).
    #[inline(always)]
    pub fn key(&self, insn: Insn) -> PropertyKey {
        #[cfg(feature = "static-code")]
        if let Some(keys) = self.code.image_keys() {
            return static_code::resolve(insn, keys);
        }
        self.keys[insn.imm as usize]
    }

    /// The distinct atoms the instructions name as property keys, with the
    /// function's name: what a live dynamic unit keeps alive.
    pub(crate) fn key_atoms(&self) -> Box<[crate::value::StringId]> {
        let mut atoms: Vec<crate::value::StringId> = self.key_atom_uses().collect();
        atoms.sort_unstable();
        atoms.dedup();
        atoms.into()
    }

    /// Every atom the instructions name as a property key, and the
    /// function's name.
    pub(crate) fn key_atom_uses(&self) -> impl Iterator<Item = crate::value::StringId> + '_ {
        use crate::heap::atom::KeyKind;
        let keys = self.keys.iter().copied();
        #[cfg(feature = "static-code")]
        let keys = keys.chain(
            self.code
                .iter()
                .filter(|insn| self.code.image_keys().is_some() && insn.has_key())
                .map(|&insn| self.key(insn)),
        );
        keys.filter_map(|key| match key.kind() {
            KeyKind::String(id) => Some(id),
            _ => None,
        })
        .chain(self.name_atom)
    }

    /// Bytes the unit holds in instructions, tables, positions and source
    /// text. Cache storage is charged separately by the heap's IcStore.
    pub fn bytes(&self) -> usize {
        size_of::<CodeUnit>()
            + core::mem::size_of_val(&*self.keys)
            + core::mem::size_of_val(&*self.children)
            + core::mem::size_of_val(&*self.atoms)
            + self.shared_bytes()
    }

    /// Bytes of what the units loaded from one code image share: the
    /// instructions, captures, name and metadata.
    pub(crate) fn shared_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.code) + self.shared_table_bytes()
    }

    pub(crate) fn shared_table_bytes(&self) -> usize {
        core::mem::size_of_val(&*self.captures)
            + self.debug_name.len()
            + self.metadata().map_or(0, UnitMetadata::bytes)
    }

    /// Bytes of the tables that are the runtime's alone.
    pub(crate) fn own_table_bytes(&self) -> usize {
        let keys = if Arc::strong_count(&self.keys) == 1 {
            core::mem::size_of_val(&*self.keys)
        } else {
            0
        };
        keys + core::mem::size_of_val(&*self.children) + core::mem::size_of_val(&*self.atoms)
    }

    /// The address of the instructions when a code image or another runtime
    /// shares them, to count them once.
    pub(crate) fn shared_code(&self) -> Option<*const Insn> {
        #[cfg(feature = "static-code")]
        let code = self.code.owned()?;
        #[cfg(not(feature = "static-code"))]
        let code = &self.code;
        (Arc::strong_count(code) > 1).then(|| code.as_ptr())
    }
}
