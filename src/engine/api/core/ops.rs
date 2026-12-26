//! The operations `Context` and a host function's `Scope` share, written
//! once on [`View`] and listed once in [`js_ops!`], which makes each an
//! inherent method of both handles and a method of the [`Js`] trait.

use std::any::Any;
use std::rc::Rc;

use oxide_core::heap::string::StringRepr;
use oxide_core::{Intrinsic, NativeCx, RootMark};

use super::RuntimeError;
use super::buffer::{TypedArrayKind, TypedArrayView};
use super::compile::{ScriptCompileError, compile_script, syntax_location};
use super::context::{Context, EvalOptions, FunctionBytecodeRef, ModuleBytecodeRef, QjsHelpers};
use super::exotic::{ExoticClass, ExoticScope, HostClass};
use super::function::{FunctionOptions, HostFunction, Raw, Scope, host_body};
use super::image::CodeImage;
use super::promise::PromiseCapability;
use super::property::{
    AccessorValue, CompleteOrdinaryPropertyDescriptor, DataRef, DescriptorField, InitValue, Key,
    OrdinaryPropertyDescriptor, OwnData, OwnDataRef, OwnTextRef, PropertyKey, TextRef,
    WellKnownSymbol,
};
use super::runtime::{Preloaded, PromiseSnapshot, PromiseState, Shared, slot};
use super::value::{CallableRef, ObjectRef, Slot, SymbolRef, Value};
use crate::engine::api::error::{Error, NativeErrorKind};
use crate::engine::compiler::CompileOptions;
use crate::engine::value::JsString;
use crate::engine::value::bigint::JsBigInt;

/// What every operation returns.
pub type JsResult<T> = Result<T, RuntimeError>;

/// The engine borrowed for operations: the core's view, the runtime it
/// belongs to, and the root-stack mark its temporaries are cut back to when
/// it drops.
pub(crate) struct View<'a> {
    pub(crate) core: NativeCx<'a>,
    pub(crate) shared: &'a Rc<Shared>,
    mark: RootMark,
}

/// Lowered call arguments ([`View::lower_arguments`]).
pub(crate) enum Arguments {
    Inline([oxide_core::Value; Arguments::INLINE], usize),
    Heap(Vec<oxide_core::Value>),
}

impl Arguments {
    const INLINE: usize = 8;
}

impl std::ops::Deref for Arguments {
    type Target = [oxide_core::Value];

    fn deref(&self) -> &[oxide_core::Value] {
        match self {
            Arguments::Inline(values, len) => &values[..*len],
            Arguments::Heap(values) => values,
        }
    }
}

impl Drop for View<'_> {
    fn drop(&mut self) {
        self.core.heap_mut().roots().truncate(self.mark);
    }
}

impl<'a> View<'a> {
    pub(crate) fn new(mut core: NativeCx<'a>, shared: &'a Rc<Shared>) -> Self {
        let mark = core.heap_mut().roots().mark();
        View { core, shared, mark }
    }
}

impl View<'_> {
    // ---- values ----

    /// Copies a core value out: primitives as data, objects and symbols as
    /// new handles. `value` must still be live (just returned or rooted).
    pub(crate) fn lift(&mut self, value: oxide_core::Value) -> JsResult<Value> {
        use oxide_core::value::Kind;
        Ok(match value.kind() {
            Kind::Undefined => Value::Undefined,
            Kind::Null => Value::Null,
            Kind::Bool => Value::Bool(value.as_bool().unwrap_or(false)),
            Kind::Int32 => Value::Int(value.as_int32().unwrap_or(0)),
            Kind::Number => Value::Float(value.as_f64().unwrap_or(f64::NAN)),
            Kind::String => Value::String(match self.core.string_repr(value) {
                Some(StringRepr::OneByte(units)) => JsString::try_from_latin1(units)?,
                Some(StringRepr::TwoByte(units)) => JsString::try_from_utf16_slice(units)?,
                None => JsString::from_static(""),
            }),
            Kind::BigInt => {
                let decimal = self.core.bigint_decimal(value).unwrap_or_default();
                Value::BigInt(
                    JsBigInt::from_decimal_unchecked(&decimal)
                        .ok_or(RuntimeError::Invariant("a BigInt's decimal text"))?,
                )
            }
            Kind::Symbol => Value::Symbol(SymbolRef {
                slot: slot(self.shared, self.core.hold(value), value),
            }),
            Kind::Object => Value::Object(ObjectRef {
                slot: slot(self.shared, self.core.hold(value), value),
            }),
            _ => Value::Undefined,
        })
    }

    pub(crate) fn lift_object(&mut self, object: oxide_core::ObjectId) -> ObjectRef {
        let value = oxide_core::Value::object(object);
        ObjectRef {
            slot: slot(self.shared, self.core.hold(value), value),
        }
    }

    /// The core value of `value`, rooted until the view drops.
    pub(crate) fn lower(&mut self, value: &Value) -> JsResult<oxide_core::Value> {
        let lowered = match value {
            Value::Undefined => oxide_core::Value::UNDEFINED,
            Value::Null => oxide_core::Value::NULL,
            Value::Bool(value) => oxide_core::Value::bool(*value),
            Value::Int(value) => oxide_core::Value::int32(*value),
            Value::Float(value) => oxide_core::Value::number(*value),
            Value::String(text) => {
                let value = match (text.flat_latin1(), text.flat_utf16()) {
                    (Some(units), _) => {
                        self.core.new_string_repr(StringRepr::OneByte(units.into()))
                    }
                    (_, Some(units)) => self.core.new_string_units(units),
                    _ => self
                        .core
                        .new_string_units(&text.utf16_units().collect::<Vec<_>>()),
                }?;
                self.temp(value);
                value
            }
            Value::BigInt(big) => {
                let decimal = big
                    .to_string_radix(10)
                    .map_err(|error| RuntimeError::Internal(format!("{error:?}")))?;
                let value = self
                    .core
                    .new_bigint(&decimal)
                    .ok_or(RuntimeError::Invariant("a BigInt's decimal text"))??;
                self.temp(value);
                value
            }
            Value::Symbol(symbol) => self.own(symbol.slot.as_ref())?,
            Value::Object(object) => self.own(object.slot.as_ref())?,
        };
        Ok(lowered)
    }

    pub(crate) fn lower_all(&mut self, values: &[Value]) -> JsResult<Vec<oxide_core::Value>> {
        values.iter().map(|value| self.lower(value)).collect()
    }

    /// The arguments of a call, lowered: up to [`Arguments::INLINE`] in
    /// place, so a call with a few arguments allocates nothing for them.
    pub(crate) fn lower_arguments(&mut self, values: &[Value]) -> JsResult<Arguments> {
        if values.len() > Arguments::INLINE {
            return Ok(Arguments::Heap(self.lower_all(values)?));
        }
        let mut inline = [oxide_core::Value::UNDEFINED; Arguments::INLINE];
        for (slot, value) in inline.iter_mut().zip(values) {
            *slot = self.lower(value)?;
        }
        Ok(Arguments::Inline(inline, values.len()))
    }

    /// The value a handle of this runtime holds.
    pub(crate) fn own(&self, slot: &Slot) -> JsResult<oxide_core::Value> {
        if slot.of(self.shared) {
            Ok(slot.value)
        } else if slot.shared.strong_count() == 0 {
            Err(RuntimeError::Invariant("a value of a dropped runtime"))
        } else {
            Err(RuntimeError::Invariant("a value of another runtime"))
        }
    }

    pub(crate) fn object(&self, object: &ObjectRef) -> JsResult<oxide_core::ObjectId> {
        self.own(&object.slot)?
            .as_object()
            .ok_or(RuntimeError::Invariant("an object reference"))
    }

    fn function(&mut self, callable: &CallableRef) -> JsResult<oxide_core::Value> {
        Ok(oxide_core::Value::object(
            self.object(callable.as_object())?,
        ))
    }

    fn temp(&mut self, value: oxide_core::Value) {
        self.core.heap_mut().roots().push(value);
    }

    /// The core key of `key`, rooted until the view drops.
    pub(crate) fn key(&mut self, key: &PropertyKey) -> JsResult<oxide_core::PropertyKey> {
        let key = match &key.0 {
            Key::Index(index) => oxide_core::PropertyKey::index(*index).map_or_else(
                || {
                    let units: Vec<u16> = index.to_string().encode_utf16().collect();
                    self.core.key_from_units(&units)
                },
                Ok,
            )?,
            // A key used again is found by its string's identity; else a
            // flat string is read in place: a key whose atom exists costs a
            // lookup and no allocation.
            Key::String(text) => {
                let collections = self.core.heap().gc().stats.collections;
                let cached = self.shared.key_atoms.borrow_mut().get(collections, text);
                if let Some(key) = cached {
                    key
                } else {
                    self.intern_key_text(text)?
                }
            }
            // The symbol's handle roots it.
            Key::Symbol(symbol) => {
                let value = self.own(&symbol.slot)?;
                return self
                    .core
                    .key_from_symbol(value)
                    .ok_or(RuntimeError::Invariant("a symbol reference"));
            }
        };
        // An atom lives only while something names it.
        if let Some(value) = key.heap_value() {
            self.temp(value);
        }
        Ok(key)
    }

    /// The core key of a string key's text, noted for the next use of the
    /// same string.
    fn intern_key_text(&mut self, text: &JsString) -> JsResult<oxide_core::PropertyKey> {
        let key = match (text.flat_latin1(), text.flat_utf16()) {
            (Some(bytes), _) => self.core.key_from_latin1(bytes)?,
            (_, Some(units)) => self.core.key_from_units(units)?,
            _ => {
                let units: Vec<u16> = text.utf16_units().collect();
                self.core.key_from_units(&units)?
            }
        };
        // interning may collect: the entry belongs to the epoch after it
        let collections = self.core.heap().gc().stats.collections;
        self.shared
            .key_atoms
            .borrow_mut()
            .put(collections, text, key);
        Ok(key)
    }

    /// The API key of a core key.
    pub(crate) fn lift_key(&mut self, key: oxide_core::PropertyKey) -> JsResult<PropertyKey> {
        // A string key is copied from its flat representation once, and
        // kept until the next collection for the next lift of the same atom.
        if let oxide_core::heap::atom::KeyKind::String(id) = key.kind() {
            let collections = self.core.heap().gc().stats.collections;
            let cached = self
                .shared
                .key_texts
                .borrow_mut()
                .get(collections, id.index());
            if let Some(text) = cached {
                return Ok(PropertyKey(Key::String(text)));
            }
            let text = match self.core.string_repr(oxide_core::Value::string(id)) {
                Some(StringRepr::OneByte(units)) => JsString::try_from_latin1(units)?,
                Some(StringRepr::TwoByte(units)) => JsString::try_from_utf16_slice(units)?,
                None => JsString::from_static(""),
            };
            self.shared
                .key_texts
                .borrow_mut()
                .put(collections, id.index(), &text);
            return Ok(PropertyKey(Key::String(text)));
        }
        Ok(match self.core.key_name(key) {
            oxide_core::KeyName::Index(index) => PropertyKey(Key::Index(index)),
            oxide_core::KeyName::String(units) => {
                PropertyKey(Key::String(JsString::try_from_utf16(units)?))
            }
            oxide_core::KeyName::Symbol(symbol) => match self.lift(symbol)? {
                Value::Symbol(symbol) => PropertyKey(Key::Symbol(symbol)),
                _ => return Err(RuntimeError::Invariant("a symbol key")),
            },
        })
    }

    /// The error a throw returns: the thrown value, lifted. An interrupt is
    /// `Interrupted`, and the outermost entry ends its unwinding.
    pub(crate) fn thrown(&mut self, thrown: oxide_core::Throw) -> RuntimeError {
        if self.core.is_interrupted() {
            if self.core.owns_code() {
                self.core.clear_interrupted();
            }
            return RuntimeError::Interrupted;
        }
        let out_of_memory = self.core.intrinsic(Intrinsic::OutOfMemoryError);
        if thrown.0.as_object() == Some(out_of_memory) {
            return RuntimeError::OutOfMemory;
        }
        match self.lift(thrown.0) {
            Ok(value) => RuntimeError::Exception(value),
            Err(error) => error,
        }
    }

    /// Converts a core result, lifting a throw.
    pub(crate) fn complete(
        &mut self,
        result: Result<oxide_core::Value, oxide_core::Throw>,
    ) -> JsResult<Value> {
        match result {
            Ok(value) => self.lift(value),
            Err(thrown) => Err(self.thrown(thrown)),
        }
    }

    pub(crate) fn complete_with<T>(&mut self, result: Result<T, oxide_core::Throw>) -> JsResult<T> {
        result.map_err(|thrown| self.thrown(thrown))
    }

    /// A descriptor in the core's form, its values rooted until the view
    /// drops. Accessor fields that are not callable were rejected by the
    /// type already.
    pub(crate) fn lower_descriptor(
        &mut self,
        descriptor: &OrdinaryPropertyDescriptor,
    ) -> JsResult<oxide_core::PropertyDescriptor> {
        let accessor = |view: &mut Self, field: &DescriptorField<AccessorValue>| match field {
            DescriptorField::Absent => Ok(None),
            DescriptorField::Present(AccessorValue::Undefined) => {
                Ok(Some(oxide_core::Value::UNDEFINED))
            }
            DescriptorField::Present(AccessorValue::Callable(function)) => {
                view.own(&function.0.slot).map(Some)
            }
        };
        Ok(oxide_core::PropertyDescriptor {
            value: match &descriptor.value {
                DescriptorField::Absent => None,
                DescriptorField::Present(value) => Some(self.lower(value)?),
            },
            get: accessor(self, &descriptor.get)?,
            set: accessor(self, &descriptor.set)?,
            writable: descriptor.writable.into_option(),
            enumerable: descriptor.enumerable.into_option(),
            configurable: descriptor.configurable.into_option(),
        })
    }

    fn lift_descriptor(
        &mut self,
        descriptor: oxide_core::PropertyDescriptor,
    ) -> JsResult<CompleteOrdinaryPropertyDescriptor> {
        if descriptor.is_accessor() {
            let callable = |view: &mut Self, value: Option<oxide_core::Value>| {
                Ok::<_, RuntimeError>(match value {
                    Some(value) if !value.is_undefined() => match view.lift(value)? {
                        Value::Object(object) => Some(CallableRef(object)),
                        _ => None,
                    },
                    _ => None,
                })
            };
            Ok(CompleteOrdinaryPropertyDescriptor::Accessor {
                get: callable(self, descriptor.get)?,
                set: callable(self, descriptor.set)?,
                enumerable: descriptor.enumerable.unwrap_or(false),
                configurable: descriptor.configurable.unwrap_or(false),
            })
        } else {
            let value = descriptor.value.unwrap_or(oxide_core::Value::UNDEFINED);
            Ok(CompleteOrdinaryPropertyDescriptor::Data {
                value: self.lift(value)?,
                writable: descriptor.writable.unwrap_or(false),
                enumerable: descriptor.enumerable.unwrap_or(false),
                configurable: descriptor.configurable.unwrap_or(false),
            })
        }
    }

    // ---- scripts ----

    pub(crate) fn eval(&mut self, source: &str) -> JsResult<Value> {
        self.eval_bytes(source.as_bytes())
    }

    pub(crate) fn eval_bytes(&mut self, source: &[u8]) -> JsResult<Value> {
        self.eval_bytes_with_filename(source, crate::engine::compiler::DEFAULT_EVAL_FILENAME)
    }

    pub(crate) fn eval_with_filename(&mut self, source: &str, filename: &str) -> JsResult<Value> {
        self.eval_bytes_with_filename(source.as_bytes(), filename)
    }

    pub(crate) fn eval_with_options(
        &mut self,
        source: &str,
        options: &EvalOptions,
    ) -> JsResult<Value> {
        self.eval_bytes_with_options(source.as_bytes(), options)
    }

    pub(crate) fn eval_bytes_with_options(
        &mut self,
        source: &[u8],
        options: &EvalOptions,
    ) -> JsResult<Value> {
        let script = self.compile_script_bytes(source, &options.filename, options.transient)?;
        self.execute(&script)
    }

    pub(crate) fn eval_bytes_with_filename(
        &mut self,
        source: &[u8],
        filename: &str,
    ) -> JsResult<Value> {
        let script = self.compile_bytes_with_filename(source, filename)?;
        self.execute(&script)
    }

    pub(crate) fn compile(&mut self, source: &str) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes(source.as_bytes())
    }

    pub(crate) fn compile_bytes(&mut self, source: &[u8]) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes_with_filename(source, crate::engine::compiler::DEFAULT_EVAL_FILENAME)
    }

    pub(crate) fn compile_with_filename(
        &mut self,
        source: &str,
        filename: &str,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes_with_filename(source.as_bytes(), filename)
    }

    pub(crate) fn compile_with_options(
        &mut self,
        source: &str,
        options: &CompileOptions,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_bytes_with_options(source.as_bytes(), options)
    }

    pub(crate) fn compile_bytes_with_options(
        &mut self,
        source: &[u8],
        options: &CompileOptions,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_script_bytes(source, &options.filename, options.transient)
    }

    pub(crate) fn compile_bytes_with_filename(
        &mut self,
        source: &[u8],
        filename: &str,
    ) -> JsResult<FunctionBytecodeRef> {
        self.compile_script_bytes(source, filename, false)
    }

    /// Compiles `source` as a script named `filename`; `transient` code goes
    /// in the heap, which frees it once no function names it. Inside a host
    /// function all code is transient.
    fn compile_script_bytes(
        &mut self,
        source: &[u8],
        filename: &str,
        transient: bool,
    ) -> JsResult<FunctionBytecodeRef> {
        let debug_info = self.shared.debug_info.get();
        let lowered = {
            let mut compiler = self.core.compiler(transient);
            compile_script(&mut compiler, source, filename, debug_info)
        };
        match lowered {
            Ok(lowered) => Ok(FunctionBytecodeRef::new(
                self.lift_object(lowered.function),
                #[cfg(test)]
                source,
                #[cfg(test)]
                filename,
                #[cfg(test)]
                debug_info,
            )),
            Err(ScriptCompileError::Front(error)) => {
                Err(self.throw_compile_error(&error, source, filename))
            }
            Err(ScriptCompileError::Lower(error)) => match error {
                crate::engine::compiler::register::LowerError::Syntax(message) => {
                    let error = Error::new(crate::engine::api::error::ErrorKind::Syntax, message);
                    Err(self.throw_compile_error(&error, source, filename))
                }
                other => Err(other.into()),
            },
        }
    }

    /// A front-end error thrown as QuickJS's `JS_Eval` throws it: an error
    /// object of its kind whose `stack` is its location.
    fn throw_compile_error(
        &mut self,
        error: &Error,
        source: &[u8],
        filename: &str,
    ) -> RuntimeError {
        use crate::engine::api::error::ErrorKind;
        let kind = match error.kind() {
            ErrorKind::Syntax => oxide_core::ErrorKind::Syntax,
            ErrorKind::Type => oxide_core::ErrorKind::Type,
            ErrorKind::Reference => oxide_core::ErrorKind::Reference,
            ErrorKind::Range => oxide_core::ErrorKind::Range,
            ErrorKind::JsInternal => oxide_core::ErrorKind::Internal,
            ErrorKind::Unsupported => {
                return RuntimeError::Unsupported("constructs of this source");
            }
            ErrorKind::Internal | ErrorKind::Io => return RuntimeError::Compile(error.clone()),
        };
        let created = match syntax_location(error, source) {
            Some((line, column)) => {
                self.core
                    .new_located_error(kind, error.message(), filename, line, column)
            }
            None => self.core.new_error(kind, error.message()),
        };
        match created {
            Ok(thrown) => self.thrown(oxide_core::Throw(thrown)),
            Err(error) => error.into(),
        }
    }

    pub(crate) fn execute(&mut self, script: &FunctionBytecodeRef) -> JsResult<Value> {
        let function = self.object(script.function())?;
        let result = self.core.run_script(function);
        self.complete(result)
    }

    // ---- modules ----

    pub(crate) fn compile_module(&mut self, source: &str) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes(source.as_bytes())
    }

    pub(crate) fn compile_module_bytes(&mut self, source: &[u8]) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_filename(
            source,
            crate::engine::compiler::DEFAULT_EVAL_FILENAME,
        )
    }

    pub(crate) fn compile_module_with_filename(
        &mut self,
        source: &str,
        filename: &str,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_filename(source.as_bytes(), filename)
    }

    pub(crate) fn compile_module_bytes_with_options(
        &mut self,
        source: &[u8],
        options: &CompileOptions,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_filename(source, &options.filename)
    }

    pub(crate) fn compile_module_bytes_with_filename(
        &mut self,
        source: &[u8],
        filename: &str,
    ) -> JsResult<ModuleBytecodeRef> {
        self.compile_module_bytes_with_import_meta(source, filename, Vec::new())
    }

    pub(crate) fn compile_module_bytes_with_import_meta(
        &mut self,
        source: &[u8],
        filename: &str,
        import_meta: Vec<(String, Value)>,
    ) -> JsResult<ModuleBytecodeRef> {
        let debug_info = self.shared.debug_info.get();
        let compiled = {
            let mut compiler = self.core.compiler(false);
            super::compile::compile_module(&mut compiler, filename, source, debug_info)
        };
        match compiled {
            Ok((
                oxide_core::vm::module::ModuleSource::Compiled {
                    function, tables, ..
                },
                _,
            )) => {
                let function = self.lift_object(function);
                // A second module of the same name replaces the first for
                // later imports, as a fresh `JS_Eval` does.
                self.core.forget_module(filename);
                self.shared.modules.borrow_mut().insert(
                    filename.to_owned(),
                    Preloaded::Compiled {
                        function,
                        tables,
                        import_meta,
                    },
                );
                Ok(ModuleBytecodeRef::new(filename))
            }
            Ok(_) => Err(RuntimeError::Invariant("a compiled module")),
            Err(super::compile::ModuleCompileError::Front(error)) => {
                Err(self.throw_compile_error(&error, source, filename))
            }
            Err(super::compile::ModuleCompileError::Core(failure)) => {
                let thrown = self.core.new_error(failure.kind, &failure.message)?;
                Err(self.thrown(oxide_core::Throw(thrown)))
            }
        }
    }

    pub(crate) fn execute_module(&mut self, module: &ModuleBytecodeRef) -> JsResult<Value> {
        let result = self.core.run_module(module.name());
        self.complete(result)
    }

    // ---- calls ----

    pub(crate) fn call(
        &mut self,
        callable: &CallableRef,
        this_value: Value,
        arguments: &[Value],
    ) -> JsResult<Value> {
        let function = self.function(callable)?;
        let this = self.lower(&this_value)?;
        let args = self.lower_arguments(arguments)?;
        let result = self.core.call(function, this, &args);
        self.complete(result)
    }

    pub(crate) fn construct(
        &mut self,
        constructor: &CallableRef,
        arguments: &[Value],
    ) -> JsResult<Value> {
        self.construct_with_new_target(constructor, constructor, arguments)
    }

    pub(crate) fn construct_with_new_target(
        &mut self,
        constructor: &CallableRef,
        new_target: &CallableRef,
        arguments: &[Value],
    ) -> JsResult<Value> {
        let function = self.function(constructor)?;
        let target = self.function(new_target)?;
        let args = self.lower_arguments(arguments)?;
        if !self.core.is_constructor(function) {
            let error = self
                .core
                .new_error(oxide_core::ErrorKind::Type, "not a constructor")?;
            return Err(self.thrown(oxide_core::Throw(error)));
        }
        let result = self.core.construct(function, &args, target);
        self.complete(result)
    }

    // ---- objects ----

    pub(crate) fn new_object(&mut self) -> JsResult<ObjectRef> {
        let object = self.core.new_object()?;
        Ok(self.lift_object(object))
    }

    pub(crate) fn new_object_with_prototype(
        &mut self,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<ObjectRef> {
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let object = self.core.new_object_with_prototype(prototype)?;
        Ok(self.lift_object(object))
    }

    pub(crate) fn new_array(&mut self) -> JsResult<ObjectRef> {
        self.new_array_from_values(Vec::new())
    }

    pub(crate) fn new_array_from_values(&mut self, values: Vec<Value>) -> JsResult<ObjectRef> {
        let values = self.lower_all(&values)?;
        let result = self.core.new_array_from(&values);
        let array = self.complete_with(result)?;
        Ok(self.lift_object(array))
    }

    pub(crate) fn get_own_property(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
    ) -> JsResult<Option<CompleteOrdinaryPropertyDescriptor>> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let result = self.core.get_own_property(id, key);
        match self.complete_with(result)? {
            Some(descriptor) => self.lift_descriptor(descriptor).map(Some),
            None => Ok(None),
        }
    }

    pub(crate) fn define_own_property(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
        descriptor: &OrdinaryPropertyDescriptor,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let descriptor = self.lower_descriptor(descriptor)?;
        let result = self.core.define_own_property(id, key, &descriptor);
        self.complete_with(result)
    }

    pub(crate) fn get_property(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
    ) -> JsResult<Value> {
        self.get_property_with_receiver(object, key, Value::Object(object.clone()))
    }

    pub(crate) fn get_property_with_receiver(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
        receiver: Value,
    ) -> JsResult<Value> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let receiver = self.lower(&receiver)?;
        let result = self.core.get(id, key, receiver);
        self.complete(result)
    }

    pub(crate) fn set_property(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
        value: Value,
    ) -> JsResult<bool> {
        self.set_property_with_receiver(object, key, value, Value::Object(object.clone()))
    }

    pub(crate) fn set_property_with_receiver(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
        value: Value,
        receiver: Value,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let value = self.lower(&value)?;
        let receiver = self.lower(&receiver)?;
        let result = self.core.set(id, key, value, receiver);
        self.complete_with(result)
    }

    pub(crate) fn delete_property(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let result = self.core.delete_property(id, key);
        self.complete_with(result)
    }

    pub(crate) fn has_property(&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let result = self.core.has_property(id, key);
        self.complete_with(result)
    }

    pub(crate) fn has_own_property(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let key = self.key(key)?;
        let result = self.core.has_own_property(id, key);
        self.complete_with(result)
    }

    pub(crate) fn own_property_keys(&mut self, object: &ObjectRef) -> JsResult<Vec<PropertyKey>> {
        let id = self.object(object)?;
        let result = self.core.own_property_keys(id);
        let keys = self.complete_with(result)?;
        keys.into_iter().map(|key| self.lift_key(key)).collect()
    }

    pub(crate) fn get_prototype_of(&mut self, object: &ObjectRef) -> JsResult<Option<ObjectRef>> {
        let id = self.object(object)?;
        let result = self.core.get_prototype_of(id);
        let prototype = self.complete_with(result)?;
        Ok(prototype.map(|prototype| self.lift_object(prototype)))
    }

    pub(crate) fn set_prototype_of(
        &mut self,
        object: &ObjectRef,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let result = self.core.set_prototype_of(id, prototype);
        self.complete_with(result)
    }

    pub(crate) fn as_callable(&mut self, object: &ObjectRef) -> JsResult<Option<CallableRef>> {
        let value = self.own(&object.slot)?;
        Ok(self
            .core
            .is_callable(value)
            .then(|| CallableRef(object.clone())))
    }

    pub(crate) fn is_constructor(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let value = self.own(&object.slot)?;
        Ok(self.core.is_constructor(value))
    }

    pub(crate) fn is_array_object(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let value = self.own(&object.slot)?;
        let result = self.core.is_array(value);
        self.complete_with(result)
    }

    /// The core value of `init`, rooted until the view drops: Rust text made
    /// a heap string in one copy.
    fn lower_init(&mut self, init: &InitValue<'_>) -> JsResult<oxide_core::Value> {
        match init {
            InitValue::Value(value) => self.lower(value),
            InitValue::Text(text) => {
                if text.len() > JsString::MAX_LEN && text.encode_utf16().count() > JsString::MAX_LEN
                {
                    return Err(crate::engine::value::JsStringError::TooLong.into());
                }
                let value = self.core.new_string_repr(StringRepr::from_text(text))?;
                self.temp(value);
                Ok(value)
            }
            InitValue::Object(entries) => self.object_from(entries).map(oxide_core::Value::object),
            InitValue::Array(values) => self.array_from(values).map(oxide_core::Value::object),
        }
    }

    /// [`Self::new_object_from`]'s object, rooted until the view drops.
    fn object_from(
        &mut self,
        entries: &[(PropertyKey, InitValue<'_>)],
    ) -> JsResult<oxide_core::ObjectId> {
        let object = self.core.new_object()?;
        self.temp(oxide_core::Value::object(object));
        for (key, value) in entries {
            let key = self.key(key)?;
            let value = self.lower_init(value)?;
            let descriptor = oxide_core::PropertyDescriptor {
                value: Some(value),
                get: None,
                set: None,
                writable: Some(true),
                enumerable: Some(true),
                configurable: Some(true),
            };
            let result = self.core.define_own_property(object, key, &descriptor);
            if !self.complete_with(result)? {
                return Err(RuntimeError::Invariant("a new object's data property"));
            }
        }
        Ok(object)
    }

    /// [`Self::new_array_from_inits`]'s array, rooted until the view drops.
    fn array_from(&mut self, values: &[InitValue<'_>]) -> JsResult<oxide_core::ObjectId> {
        let mut lowered = Vec::with_capacity(values.len());
        for value in values {
            lowered.push(self.lower_init(value)?);
        }
        let result = self.core.new_array_from(&lowered);
        let array = self.complete_with(result)?;
        self.temp(oxide_core::Value::object(array));
        Ok(array)
    }

    /// A plain object inheriting from `%Object.prototype%` with `entries` as
    /// its own data properties in order, each by `CreateDataProperty`: no
    /// `[[Set]]`, so no setter runs and no receiver is lowered. A key given
    /// twice keeps its first place and its last value. A nested
    /// [`InitValue::Object`] or [`InitValue::Array`] is made in the same
    /// crossing, with no handle of its own.
    pub(crate) fn new_object_from(
        &mut self,
        entries: &[(PropertyKey, InitValue<'_>)],
    ) -> JsResult<ObjectRef> {
        let object = self.object_from(entries)?;
        Ok(self.lift_object(object))
    }

    /// `CreateArrayFromList` of `values`, Rust text made heap strings in one
    /// copy, nested objects and arrays made in the same crossing.
    pub(crate) fn new_array_from_inits(&mut self, values: &[InitValue<'_>]) -> JsResult<ObjectRef> {
        let array = self.array_from(values)?;
        Ok(self.lift_object(array))
    }

    /// The own properties of a plain object, in `[[OwnPropertyKeys]]` order:
    /// `None` unless `object` is ordinary with no internal slots (not an
    /// array, a function or any builtin or host object), inherits from
    /// `prototype`, and has only data properties. Runs no code.
    pub(crate) fn plain_own_data(
        &mut self,
        object: &ObjectRef,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<Option<Vec<OwnData>>> {
        let id = self.object(object)?;
        if self.core.object_kind(id) != oxide_core::ObjectKind::Ordinary {
            return Ok(None);
        }
        let expected = prototype.map(|p| self.object(p)).transpose()?;
        let result = self.core.get_prototype_of(id);
        if self.complete_with(result)? != expected {
            return Ok(None);
        }
        let result = self.core.own_property_keys(id);
        let keys = self.complete_with(result)?;
        let mut entries = Vec::with_capacity(keys.len());
        for key in keys {
            let result = self.core.get_own_property(id, key);
            let Some(descriptor) = self.complete_with(result)? else {
                continue;
            };
            if descriptor.is_accessor() {
                return Ok(None);
            }
            let value = descriptor.value.unwrap_or(oxide_core::Value::UNDEFINED);
            entries.push(OwnData {
                key: self.lift_key(key)?,
                value: self.lift(value)?,
                enumerable: descriptor.enumerable.unwrap_or(false),
            });
        }
        Ok(Some(entries))
    }

    /// [`Self::plain_own_data`] shown to `visit` a property at a time, a
    /// string borrowed from the heap and a callable marked, with no handle
    /// or copy made for either. `Some(true)` when every property was shown,
    /// `Some(false)` when `visit` stopped (it returned false), `None` when
    /// the object is not one this reads (as `plain_own_data`); `visit` may
    /// have seen some properties before an accessor said so. Runs no code.
    pub(crate) fn visit_plain_own_data(
        &mut self,
        object: &ObjectRef,
        prototype: Option<&ObjectRef>,
        visit: &mut dyn FnMut(OwnDataRef<'_>) -> bool,
    ) -> JsResult<Option<bool>> {
        let Some(entries) = self.plain_entries(object, prototype)? else {
            return Ok(None);
        };
        let result = (|| {
            for &(key, value, enumerable) in &entries {
                let key = self.lift_key(key)?;
                let value = match self.data_ref(value)? {
                    Some(value) => value,
                    None => DataRef::Text(self.text_ref(value)),
                };
                if !visit(OwnDataRef {
                    key: &key,
                    enumerable,
                    value,
                }) {
                    return Ok(Some(false));
                }
            }
            Ok(Some(true))
        })();
        self.give_back_entries(entries);
        result
    }

    /// [`Self::visit_plain_own_data`] with each key shown as its text,
    /// borrowed from the heap: no key is lifted. `None` also when the object
    /// has a symbol-keyed property, which has no text.
    pub(crate) fn visit_plain_own_text(
        &mut self,
        object: &ObjectRef,
        prototype: Option<&ObjectRef>,
        visit: &mut dyn FnMut(OwnTextRef<'_>) -> bool,
    ) -> JsResult<Option<bool>> {
        let Some(entries) = self.plain_entries(object, prototype)? else {
            return Ok(None);
        };
        if entries
            .iter()
            .any(|(key, _, _)| matches!(key.kind(), oxide_core::heap::atom::KeyKind::Symbol(_)))
        {
            self.give_back_entries(entries);
            return Ok(None);
        }
        let result = (|| {
            for &(key, value, enumerable) in &entries {
                let lifted = self.data_ref_owned(value)?;
                let oxide_core::heap::atom::KeyKind::String(name) = key.kind() else {
                    continue;
                };
                let key = self.text_ref(oxide_core::Value::string(name));
                let value = match lifted {
                    Some(value) => value,
                    None => DataRef::Text(self.text_ref(value)),
                };
                if !visit(OwnTextRef {
                    key,
                    enumerable,
                    value,
                }) {
                    return Ok(Some(false));
                }
            }
            Ok(Some(true))
        })();
        self.give_back_entries(entries);
        result
    }

    /// An Array's elements, `0` to its `length`, shown to `visit` one at a
    /// time as [`Self::visit_plain_own_data`] shows values: a string
    /// borrowed from the heap, a callable marked, the rest lifted. `None`
    /// unless `object` is an Array in its dense form with no hole below its
    /// length; `Some(false)` when `visit` stopped. Runs no code.
    pub(crate) fn visit_dense_array(
        &mut self,
        object: &ObjectRef,
        visit: &mut dyn FnMut(DataRef<'_>) -> bool,
    ) -> JsResult<Option<bool>> {
        let id = self.object(object)?;
        let mut elements = std::mem::take(&mut *self.shared.dense_elements.borrow_mut());
        elements.clear();
        if !self.core.dense_array_elements(id, &mut elements) {
            *self.shared.dense_elements.borrow_mut() = elements;
            return Ok(None);
        }
        let result = (|| {
            for &value in &elements {
                let value = match self.data_ref_owned(value)? {
                    Some(value) => value,
                    None => DataRef::Text(self.text_ref(value)),
                };
                if !visit(value) {
                    return Ok(Some(false));
                }
            }
            Ok(Some(true))
        })();
        elements.clear();
        *self.shared.dense_elements.borrow_mut() = elements;
        result
    }

    /// The entries of a plain object inheriting from `prototype`, read from
    /// its shape into the kept buffer; `None` (the buffer kept) otherwise.
    fn plain_entries(
        &mut self,
        object: &ObjectRef,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<Option<Vec<(oxide_core::PropertyKey, oxide_core::Value, bool)>>> {
        let id = self.object(object)?;
        let expected = prototype.map(|p| self.object(p)).transpose()?;
        let mut entries = std::mem::take(&mut *self.shared.plain_entries.borrow_mut());
        entries.clear();
        if !self.core.plain_data_entries(id, expected, &mut entries) {
            *self.shared.plain_entries.borrow_mut() = entries;
            return Ok(None);
        }
        Ok(Some(entries))
    }

    fn give_back_entries(
        &self,
        mut entries: Vec<(oxide_core::PropertyKey, oxide_core::Value, bool)>,
    ) {
        entries.clear();
        *self.shared.plain_entries.borrow_mut() = entries;
    }

    /// A shown value that is not a string: a callable marked, the rest
    /// lifted; `None` for a string, which [`Self::text_ref`] borrows.
    fn data_ref_owned(&mut self, value: oxide_core::Value) -> JsResult<Option<DataRef<'static>>> {
        if value.as_string().is_some() {
            return Ok(None);
        }
        if self.core.is_callable(value) {
            return Ok(Some(DataRef::Callable));
        }
        Ok(Some(DataRef::Value(self.lift(value)?)))
    }

    fn data_ref(&mut self, value: oxide_core::Value) -> JsResult<Option<DataRef<'static>>> {
        self.data_ref_owned(value)
    }

    /// The text of a string value, borrowed from the heap.
    fn text_ref(&self, value: oxide_core::Value) -> TextRef<'_> {
        match self.core.string_repr(value) {
            Some(StringRepr::OneByte(bytes)) => TextRef::Latin1(bytes),
            Some(StringRepr::TwoByte(units)) => TextRef::Utf16(units),
            None => TextRef::Latin1(&[]),
        }
    }

    /// The elements of an Array, `0` to its `length`: `None` unless `object`
    /// is an Array whose every index below its length is an own data
    /// property (no hole, which would read through the prototype, and no
    /// accessor). Runs no code.
    pub(crate) fn dense_array_values(
        &mut self,
        object: &ObjectRef,
    ) -> JsResult<Option<Vec<Value>>> {
        let id = self.object(object)?;
        if self.core.object_kind(id) != oxide_core::ObjectKind::Array {
            return Ok(None);
        }
        let length_key = self.core.key_from_latin1(b"length")?;
        let result = self.core.get_own_property(id, length_key);
        let length = match self.complete_with(result)? {
            Some(descriptor) if !descriptor.is_accessor() => descriptor.value.and_then(|value| {
                value
                    .as_int32()
                    .and_then(|length| u32::try_from(length).ok())
                    .or_else(|| {
                        value
                            .as_f64()
                            .filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= f64::from(u32::MAX))
                            .map(|n| n as u32)
                    })
            }),
            _ => None,
        };
        let Some(length) = length else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(length as usize);
        for index in 0..length {
            let Some(key) = oxide_core::PropertyKey::index(index) else {
                return Ok(None);
            };
            let result = self.core.get_own_property(id, key);
            match self.complete_with(result)? {
                Some(descriptor) if !descriptor.is_accessor() => {
                    let value = descriptor.value.unwrap_or(oxide_core::Value::UNDEFINED);
                    values.push(self.lift(value)?);
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(values))
    }

    /// Whether `object` is ordinary: no Proxy traps, no embedder hooks, no
    /// other exotic internal methods. Reading an ordinary object's own
    /// properties, keys and prototype runs no code (its accessors run only
    /// when called), so an embedder may walk one with its own state borrowed.
    pub(crate) fn is_ordinary_object(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let id = self.object(object)?;
        Ok(!self.core.object_kind(id).is_exotic())
    }

    pub(crate) fn is_error_object(&mut self, object: &ObjectRef) -> JsResult<bool> {
        let value = self.own(&object.slot)?;
        Ok(self.core.is_error(value))
    }

    // ---- conversions and printing ----

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_js_string(&mut self, value: &Value) -> JsResult<JsString> {
        let value = self.lower(value)?;
        let result = self.core.to_string(value);
        match self.complete(result)? {
            Value::String(text) => Ok(text),
            _ => Err(RuntimeError::Invariant("ToString returned a string")),
        }
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn to_number(&mut self, value: &Value) -> JsResult<f64> {
        let value = self.lower(value)?;
        let result = self.core.to_number(value);
        self.complete_with(result)
    }

    pub(crate) fn detach_array_buffer(&mut self, value: &Value) -> JsResult<()> {
        let value = self.lower(value)?;
        let result = self.core.detach_array_buffer(value);
        self.complete_with(result)
    }

    pub(crate) fn type_of(&mut self, value: &Value) -> JsResult<String> {
        let value = self.lower(value)?;
        Ok(self.core.type_of(value))
    }

    pub(crate) fn print_value(&mut self, value: &Value) -> JsResult<String> {
        let value = self.lower(value)?;
        Ok(self.core.print_value(value))
    }

    pub(crate) fn qjs_print_value_bytes(&mut self, value: &Value) -> JsResult<Vec<u8>> {
        let value = self.lower(value)?;
        Ok(self.core.print_value_bytes(value))
    }

    // ---- symbols ----

    pub(crate) fn new_symbol(&mut self, description: Option<JsString>) -> JsResult<SymbolRef> {
        let units: Option<Vec<u16>> = description.map(|text| text.utf16_units().collect());
        let symbol = self.core.new_symbol(units.as_deref())?;
        match self.lift(symbol)? {
            Value::Symbol(symbol) => Ok(symbol),
            _ => Err(RuntimeError::Invariant("a new symbol")),
        }
    }

    pub(crate) fn symbol_description(&mut self, symbol: &SymbolRef) -> JsResult<Option<JsString>> {
        let value = self.own(&symbol.slot)?;
        self.core
            .symbol_description(value)
            .map(JsString::try_from_utf16)
            .transpose()
            .map_err(RuntimeError::from)
    }

    pub(crate) fn well_known_symbol(&mut self, symbol: WellKnownSymbol) -> JsResult<SymbolRef> {
        let value = self
            .core
            .well_known_symbol(symbol.name())
            .ok_or(RuntimeError::Invariant("a well-known symbol"))?;
        match self.lift(value)? {
            Value::Symbol(symbol) => Ok(symbol),
            _ => Err(RuntimeError::Invariant("a well-known symbol")),
        }
    }

    // ---- promises ----

    pub(crate) fn promise_snapshot(
        &mut self,
        promise: &ObjectRef,
    ) -> JsResult<Option<PromiseSnapshot>> {
        let value = oxide_core::Value::object(self.object(promise)?);
        let Some((state, result)) = self.core.promise_state(value) else {
            return Ok(None);
        };
        let state = match state {
            1 => PromiseState::Fulfilled,
            2 => PromiseState::Rejected,
            _ => PromiseState::Pending,
        };
        let result = if state == PromiseState::Pending {
            Value::Undefined
        } else {
            self.lift(result)?
        };
        Ok(Some(PromiseSnapshot::new(state, result)))
    }

    pub(crate) fn new_promise(&mut self) -> JsResult<PromiseCapability> {
        let result = self.core.new_promise_capability();
        let (promise, resolve, reject) = self.complete_with(result)?;
        Ok(PromiseCapability {
            promise: self.lift_object(promise),
            resolve: CallableRef(self.lift_object(resolve)),
            reject: CallableRef(self.lift_object(reject)),
        })
    }

    pub(crate) fn promise_then(
        &mut self,
        promise: &ObjectRef,
        on_fulfilled: impl HostFunction<Raw>,
        on_rejected: impl HostFunction<Raw>,
    ) -> JsResult<ObjectRef> {
        let fulfilled = self.new_function(FunctionOptions::new("").length(1), on_fulfilled)?;
        let rejected = self.new_function(FunctionOptions::new("").length(1), on_rejected)?;
        let key = PropertyKey::from_js_string(JsString::from_static("then"));
        let then = match self.get_property(promise, &key)? {
            Value::Object(then) => self.as_callable(&then)?,
            _ => None,
        };
        let Some(then) = then else {
            return Err(self.throw_error(NativeErrorKind::Type, "not a function"));
        };
        let result = self.call(
            &then,
            Value::Object(promise.clone()),
            &[Value::from(fulfilled), Value::from(rejected)],
        )?;
        match result {
            Value::Object(promise) => Ok(promise),
            _ => Err(RuntimeError::Invariant("then returned a promise")),
        }
    }

    // ---- buffers ----

    pub(crate) fn new_array_buffer(&mut self, bytes: &[u8]) -> JsResult<ObjectRef> {
        let result = self.core.new_array_buffer(bytes.len());
        let id = self.complete_with(result)?;
        let buffer = self.lift_object(id);
        let result = self.core.array_buffer_write(id, 0, bytes);
        self.complete_with(result)?;
        Ok(buffer)
    }

    pub(crate) fn new_static_array_buffer(&mut self, bytes: &'static [u8]) -> JsResult<ObjectRef> {
        let result = self.core.new_static_array_buffer(bytes);
        let id = self.complete_with(result)?;
        Ok(self.lift_object(id))
    }

    pub(crate) fn array_buffer_len(&mut self, buffer: &ObjectRef) -> JsResult<Option<usize>> {
        let id = self.object(buffer)?;
        Ok(self.core.array_buffer_len(id))
    }

    pub(crate) fn array_buffer_to_vec(&mut self, buffer: &ObjectRef) -> JsResult<Vec<u8>> {
        let id = self.object(buffer)?;
        let mut bytes = vec![0; self.core.array_buffer_len(id).unwrap_or(0)];
        let result = self.core.array_buffer_read(id, 0, &mut bytes);
        self.complete_with(result)?;
        Ok(bytes)
    }

    pub(crate) fn with_array_buffer_bytes<R>(
        &mut self,
        buffer: &ObjectRef,
        f: impl FnOnce(&[u8]) -> R,
    ) -> JsResult<R> {
        let id = self.object(buffer)?;
        if let Some(bytes) = self.core.array_buffer_bytes(id) {
            return Ok(f(bytes));
        }
        // A shared buffer's bytes are atomics: they are copied first. A
        // detached buffer or another object throws.
        let bytes = self.array_buffer_to_vec(buffer)?;
        Ok(f(&bytes))
    }

    pub(crate) fn write_array_buffer(
        &mut self,
        buffer: &ObjectRef,
        offset: usize,
        data: &[u8],
    ) -> JsResult<()> {
        let id = self.object(buffer)?;
        let result = self.core.array_buffer_write(id, offset, data);
        self.complete_with(result)
    }

    pub(crate) fn typed_array_view(
        &mut self,
        array: &ObjectRef,
    ) -> JsResult<Option<TypedArrayView>> {
        let id = self.object(array)?;
        let Some((kind, buffer, byte_offset, length)) = self.core.typed_array_view(id) else {
            return Ok(None);
        };
        Ok(Some(TypedArrayView {
            kind,
            buffer: self.lift_object(buffer),
            byte_offset,
            length,
        }))
    }

    pub(crate) fn new_typed_array(
        &mut self,
        kind: TypedArrayKind,
        buffer: &ObjectRef,
        byte_offset: usize,
        length: Option<usize>,
    ) -> JsResult<ObjectRef> {
        let constructor = CallableRef(self.intrinsic(typed_array_constructor(kind))?);
        let mut arguments = vec![
            Value::Object(buffer.clone()),
            Value::number(byte_offset as f64),
        ];
        if let Some(length) = length {
            arguments.push(Value::number(length as f64));
        }
        match self.construct(&constructor, &arguments)? {
            Value::Object(array) => Ok(array),
            _ => Err(RuntimeError::Invariant("a typed array")),
        }
    }

    // ---- intrinsics ----

    fn intrinsic(&mut self, intrinsic: Intrinsic) -> JsResult<ObjectRef> {
        let object = self.core.intrinsic(intrinsic);
        Ok(self.lift_object(object))
    }

    pub(crate) fn global_object(&mut self) -> JsResult<ObjectRef> {
        let object = self.core.global_object();
        Ok(self.lift_object(object))
    }

    pub(crate) fn object_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::ObjectPrototype)
    }

    pub(crate) fn array_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::ArrayPrototype)
    }

    pub(crate) fn function_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::FunctionPrototype)
    }

    pub(crate) fn iterator_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::IteratorPrototype)
    }

    pub(crate) fn string_iterator_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::StringIteratorPrototype)
    }

    pub(crate) fn number_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::NumberPrototype)
    }

    pub(crate) fn boolean_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::BooleanPrototype)
    }

    pub(crate) fn string_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::StringPrototype)
    }

    pub(crate) fn symbol_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::SymbolPrototype)
    }

    pub(crate) fn bigint_prototype(&mut self) -> JsResult<ObjectRef> {
        self.intrinsic(Intrinsic::BigIntPrototype)
    }

    pub(crate) fn function_constructor(&mut self) -> JsResult<CallableRef> {
        self.intrinsic(Intrinsic::Function).map(CallableRef)
    }

    // ---- errors ----

    pub(crate) fn new_native_error(
        &mut self,
        kind: NativeErrorKind,
        message: &str,
    ) -> JsResult<Value> {
        let error = self.core.new_error(native_kind(kind), message)?;
        self.lift(error)
    }

    pub(crate) fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        match self.new_native_error(kind, message) {
            Ok(error) => RuntimeError::Exception(error),
            Err(error) => error,
        }
    }

    // ---- hosts ----

    pub(crate) fn install_performance(&mut self) -> JsResult<()> {
        self.core.install_performance()?;
        Ok(())
    }

    pub(crate) fn install_qjs_helpers(&mut self, helpers: &QjsHelpers) -> JsResult<()> {
        self.core
            .install_qjs_helpers(helpers.script_args.as_deref())?;
        if helpers.std {
            self.core.install_std()?;
        }
        Ok(())
    }

    // ---- host functions and host objects ----

    pub(crate) fn new_function<Args>(
        &mut self,
        options: FunctionOptions,
        function: impl HostFunction<Args>,
    ) -> JsResult<CallableRef> {
        let data = self.lower_all(&options.data)?;
        let body = host_body(self.shared, function);
        let object = self.core.new_host_function(
            &options.name,
            options.length,
            options.constructor,
            &data,
            body,
        )?;
        Ok(CallableRef(self.lift_object(object)))
    }

    pub(crate) fn define_function<Args>(
        &mut self,
        target: &ObjectRef,
        name: &str,
        length: u32,
        function: impl HostFunction<Args>,
    ) -> JsResult<CallableRef> {
        let function = self.new_function(FunctionOptions::new(name).length(length), function)?;
        let key = PropertyKey::from_js_string(JsString::try_from_utf8(name)?);
        let descriptor = OrdinaryPropertyDescriptor::data(
            Value::Object(function.as_object().clone()),
            true,
            false,
            true,
        );
        if !self.define_own_property(target, &key, &descriptor)? {
            let error = self.throw_error(NativeErrorKind::Type, "property is not configurable");
            return Err(error);
        }
        Ok(function)
    }

    pub(crate) fn new_host_object<T: 'static>(
        &mut self,
        value: T,
        prototype: Option<&ObjectRef>,
    ) -> JsResult<ObjectRef> {
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let object = self.core.new_host_object(prototype, Rc::new(value))?;
        Ok(self.lift_object(object))
    }

    pub(crate) fn new_host_object_sized<T: 'static>(
        &mut self,
        value: T,
        prototype: Option<&ObjectRef>,
        bytes: usize,
    ) -> JsResult<ObjectRef> {
        let prototype = prototype.map(|p| self.object(p)).transpose()?;
        let object = self
            .core
            .new_host_object_sized(prototype, Rc::new(value), bytes)?;
        Ok(self.lift_object(object))
    }

    pub(crate) fn host_object_size(&mut self, object: &ObjectRef) -> JsResult<Option<usize>> {
        let id = self.object(object)?;
        Ok(self.core.host_object_size(id))
    }

    pub(crate) fn set_host_object_size(
        &mut self,
        object: &ObjectRef,
        bytes: usize,
    ) -> JsResult<bool> {
        let id = self.object(object)?;
        Ok(self.core.set_host_object_size(id, bytes)?)
    }

    /// The host datum of the value `[[Get]]` of `key` on the core object
    /// `id` gives, with no handle made for that value.
    pub(crate) fn raw_property_host_data<T: 'static>(
        &mut self,
        id: oxide_core::ObjectId,
        key: &PropertyKey,
    ) -> JsResult<Option<Rc<T>>> {
        let key = self.key(key)?;
        let result = self.core.get(id, key, oxide_core::Value::object(id));
        let value = self.complete_with(result)?;
        Ok(value.as_object().and_then(|found| {
            self.core
                .host_data(found)
                .and_then(|data: Rc<dyn Any>| data.downcast::<T>().ok())
        }))
    }

    pub(crate) fn property_host_data<T: 'static>(
        &mut self,
        object: &ObjectRef,
        key: &PropertyKey,
    ) -> JsResult<Option<Rc<T>>> {
        let id = self.object(object)?;
        self.raw_property_host_data(id, key)
    }

    pub(crate) fn host_data<T: 'static>(&mut self, object: &ObjectRef) -> JsResult<Option<Rc<T>>> {
        let id = self.object(object)?;
        Ok(self
            .core
            .host_data(id)
            .and_then(|data: Rc<dyn Any>| data.downcast::<T>().ok()))
    }
}

fn typed_array_constructor(kind: TypedArrayKind) -> Intrinsic {
    match kind {
        TypedArrayKind::Int8 => Intrinsic::Int8Array,
        TypedArrayKind::Uint8 => Intrinsic::Uint8Array,
        TypedArrayKind::Uint8Clamped => Intrinsic::Uint8ClampedArray,
        TypedArrayKind::Int16 => Intrinsic::Int16Array,
        TypedArrayKind::Uint16 => Intrinsic::Uint16Array,
        TypedArrayKind::Int32 => Intrinsic::Int32Array,
        TypedArrayKind::Uint32 => Intrinsic::Uint32Array,
        TypedArrayKind::Float16 => Intrinsic::Float16Array,
        TypedArrayKind::Float32 => Intrinsic::Float32Array,
        TypedArrayKind::Float64 => Intrinsic::Float64Array,
        TypedArrayKind::BigInt64 => Intrinsic::BigInt64Array,
        TypedArrayKind::BigUint64 => Intrinsic::BigUint64Array,
    }
}

pub(crate) fn native_kind(kind: NativeErrorKind) -> oxide_core::ErrorKind {
    match kind {
        NativeErrorKind::Eval => oxide_core::ErrorKind::Eval,
        NativeErrorKind::Range => oxide_core::ErrorKind::Range,
        NativeErrorKind::Reference => oxide_core::ErrorKind::Reference,
        NativeErrorKind::Syntax => oxide_core::ErrorKind::Syntax,
        NativeErrorKind::Type => oxide_core::ErrorKind::Type,
        NativeErrorKind::Uri => oxide_core::ErrorKind::Uri,
        NativeErrorKind::Internal => oxide_core::ErrorKind::Internal,
        NativeErrorKind::Aggregate => oxide_core::ErrorKind::Aggregate,
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Context {}
    impl Sealed for super::Scope<'_> {}
    impl Sealed for super::ExoticScope<'_> {}
}

/// Lists every shared operation once, with its documentation, and emits it
/// as an inherent method of `Context` (one entry each, `Reentered` inside a
/// host function unless it lends the engine), an inherent method of `Scope` (on the host function's
/// view) and a method of [`Js`]. `Context` takes `&self`: its state is the
/// runtime's, behind the `Rc`.
macro_rules! js_ops {
    ($(
        $(#[$doc:meta])*
        fn $name:ident $([$($generic:tt)*])? (&mut self $(, $arg:ident: $ty:ty)* $(,)?) -> $ret:ty;
    )*) => {
        impl Context {
            $(
                $(#[$doc])*
                pub fn $name $(<$($generic)*>)? (&self $(, $arg: $ty)*) -> $ret {
                    let mut entry = self.runtime.engine()?;
                    entry.view().$name($($arg),*)
                }
            )*
        }

        impl Scope<'_> {
            $(
                $(#[$doc])*
                pub fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    self.view().$name($($arg),*)
                }
            )*
        }

        impl ExoticScope<'_> {
            $(
                $(#[$doc])*
                pub fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    self.view().$name($($arg),*)
                }
            )*
        }

        /// The operations [`Context`] and a host function's [`Scope`]
        /// share, for code generic over where it runs. Sealed; both types
        /// also have each as an inherent method, so calling one needs no
        /// import.
        pub trait Js: sealed::Sealed {
            $(
                $(#[$doc])*
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret;
            )*

            /// An error object of `kind` with `message` and a `stack` from
            /// the running frames, as the error to return:
            /// `return Err(js.throw_error(NativeErrorKind::Type, "x is required"))`.
            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError;
        }

        impl Js for Context {
            $(
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    Context::$name(self $(, $arg)*)
                }
            )*

            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
                Context::throw_error(self, kind, message)
            }
        }

        impl Js for Scope<'_> {
            $(
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    Scope::$name(self $(, $arg)*)
                }
            )*

            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
                Scope::throw_error(self, kind, message)
            }
        }

        impl Js for ExoticScope<'_> {
            $(
                fn $name $(<$($generic)*>)? (&mut self $(, $arg: $ty)*) -> $ret {
                    ExoticScope::$name(self $(, $arg)*)
                }
            )*

            fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
                ExoticScope::throw_error(self, kind, message)
            }
        }
    };
}

impl Context {
    /// [`Js::throw_error`].
    pub fn throw_error(&self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        match self.runtime.engine() {
            Ok(mut entry) => entry.view().throw_error(kind, message),
            Err(error) => error,
        }
    }
}

impl Scope<'_> {
    /// [`Js::throw_error`].
    pub fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        self.view().throw_error(kind, message)
    }
}

impl ExoticScope<'_> {
    /// [`Js::throw_error`].
    pub fn throw_error(&mut self, kind: NativeErrorKind, message: &str) -> RuntimeError {
        self.view().throw_error(kind, message)
    }
}

js_ops! {
    // ---- scripts ----

    /// Compiles and runs `source` as a script; the completion value.
    fn eval(&mut self, source: &str) -> JsResult<Value>;
    fn eval_bytes(&mut self, source: &[u8]) -> JsResult<Value>;
    fn eval_with_filename(&mut self, source: &str, filename: &str) -> JsResult<Value>;
    fn eval_with_options(&mut self, source: &str, options: &EvalOptions) -> JsResult<Value>;
    fn eval_bytes_with_options(&mut self, source: &[u8], options: &EvalOptions) -> JsResult<Value>;
    /// Compiles and runs `source` as a script named `filename`; the
    /// completion value. A syntax error is thrown (`RuntimeError::Exception`
    /// with a `SyntaxError`), as QuickJS's `JS_Eval` does.
    fn eval_bytes_with_filename(&mut self, source: &[u8], filename: &str) -> JsResult<Value>;
    fn compile(&mut self, source: &str) -> JsResult<FunctionBytecodeRef>;
    fn compile_bytes(&mut self, source: &[u8]) -> JsResult<FunctionBytecodeRef>;
    fn compile_with_filename(&mut self, source: &str, filename: &str) -> JsResult<FunctionBytecodeRef>;
    fn compile_with_options(&mut self, source: &str, options: &CompileOptions) -> JsResult<FunctionBytecodeRef>;
    fn compile_bytes_with_options(&mut self, source: &[u8], options: &CompileOptions) -> JsResult<FunctionBytecodeRef>;
    /// Compiles `source` as a script named `filename`. A syntax error is
    /// thrown (`RuntimeError::Exception` with a `SyntaxError`). Inside a
    /// host function the code is transient whatever the options say.
    fn compile_bytes_with_filename(&mut self, source: &[u8], filename: &str) -> JsResult<FunctionBytecodeRef>;
    /// Runs a compiled script with the global object as `this`.
    fn execute(&mut self, script: &FunctionBytecodeRef) -> JsResult<Value>;

    // ---- code images ----

    /// The code image of a compiled script: its units with their atoms by
    /// text and constants by value, for any runtime of this build to load.
    fn encode_image(&mut self, script: &FunctionBytecodeRef) -> JsResult<CodeImage>;
    /// Compiles `source` as the script `filename` (transient here) and
    /// returns its image. A syntax error is thrown as by `compile`.
    fn compile_image(&mut self, source: &str, filename: &str) -> JsResult<CodeImage>;
    /// Loads a code image without parsing: its atoms interned, its units
    /// published through the validator with fresh inline caches (static
    /// code, inside a host function too), its root
    /// instantiated. Run it with `execute`.
    fn load_image(&mut self, image: &CodeImage) -> JsResult<FunctionBytecodeRef>;

    // ---- modules ----

    fn compile_module(&mut self, source: &str) -> JsResult<ModuleBytecodeRef>;
    fn compile_module_bytes(&mut self, source: &[u8]) -> JsResult<ModuleBytecodeRef>;
    fn compile_module_with_filename(&mut self, source: &str, filename: &str) -> JsResult<ModuleBytecodeRef>;
    fn compile_module_bytes_with_options(&mut self, source: &[u8], options: &CompileOptions) -> JsResult<ModuleBytecodeRef>;
    fn compile_module_bytes_with_filename(&mut self, source: &[u8], filename: &str) -> JsResult<ModuleBytecodeRef>;
    /// Compiles `source` as the module `filename`, whose `import.meta`
    /// starts with `import_meta` (qjs's `url` and `main`). A syntax error is
    /// thrown.
    fn compile_module_bytes_with_import_meta(&mut self, source: &[u8], filename: &str, import_meta: Vec<(String, Value)>) -> JsResult<ModuleBytecodeRef>;
    /// Links and evaluates a compiled module and what it imports; the
    /// promise of its evaluation.
    fn execute_module(&mut self, module: &ModuleBytecodeRef) -> JsResult<Value>;

    // ---- calls ----

    fn call(&mut self, callable: &CallableRef, this_value: Value, arguments: &[Value]) -> JsResult<Value>;
    fn construct(&mut self, constructor: &CallableRef, arguments: &[Value]) -> JsResult<Value>;
    fn construct_with_new_target(&mut self, constructor: &CallableRef, new_target: &CallableRef, arguments: &[Value]) -> JsResult<Value>;

    // ---- objects ----

    fn new_object(&mut self) -> JsResult<ObjectRef>;
    fn new_object_with_prototype(&mut self, prototype: Option<&ObjectRef>) -> JsResult<ObjectRef>;
    fn new_array(&mut self) -> JsResult<ObjectRef>;
    fn new_array_from_values(&mut self, values: Vec<Value>) -> JsResult<ObjectRef>;
    fn get_own_property(&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<Option<CompleteOrdinaryPropertyDescriptor>>;
    fn define_own_property(&mut self, object: &ObjectRef, key: &PropertyKey, descriptor: &OrdinaryPropertyDescriptor) -> JsResult<bool>;
    fn get_property(&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<Value>;
    fn get_property_with_receiver(&mut self, object: &ObjectRef, key: &PropertyKey, receiver: Value) -> JsResult<Value>;
    fn set_property(&mut self, object: &ObjectRef, key: &PropertyKey, value: Value) -> JsResult<bool>;
    fn set_property_with_receiver(&mut self, object: &ObjectRef, key: &PropertyKey, value: Value, receiver: Value) -> JsResult<bool>;
    fn delete_property(&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<bool>;
    fn has_property(&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<bool>;
    fn has_own_property(&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<bool>;
    fn own_property_keys(&mut self, object: &ObjectRef) -> JsResult<Vec<PropertyKey>>;
    fn get_prototype_of(&mut self, object: &ObjectRef) -> JsResult<Option<ObjectRef>>;
    fn set_prototype_of(&mut self, object: &ObjectRef, prototype: Option<&ObjectRef>) -> JsResult<bool>;
    /// The object as a callable reference; `None` when it is not callable.
    fn as_callable(&mut self, object: &ObjectRef) -> JsResult<Option<CallableRef>>;
    fn is_constructor(&mut self, object: &ObjectRef) -> JsResult<bool>;
    /// `IsArray`.
    fn is_array_object(&mut self, object: &ObjectRef) -> JsResult<bool>;
    fn is_error_object(&mut self, object: &ObjectRef) -> JsResult<bool>;
    /// Whether the object has no exotic internal methods (no Proxy, no host
    /// hooks): reading its own properties and prototype runs no code.
    fn is_ordinary_object(&mut self, object: &ObjectRef) -> JsResult<bool>;
    /// A plain object inheriting from `%Object.prototype%` with `entries` as
    /// its own data properties, each by `CreateDataProperty` (no setter runs).
    fn new_object_from(&mut self, entries: &[(PropertyKey, InitValue<'_>)]) -> JsResult<ObjectRef>;
    /// `CreateArrayFromList(values)`, Rust text made strings in one copy.
    fn new_array_from_inits(&mut self, values: &[InitValue<'_>]) -> JsResult<ObjectRef>;
    /// A plain object's own properties in order, when it is ordinary with no
    /// internal slots, inherits from `prototype` and has only data
    /// properties; `None` otherwise. Runs no code.
    fn plain_own_data(&mut self, object: &ObjectRef, prototype: Option<&ObjectRef>) -> JsResult<Option<Vec<OwnData>>>;
    /// An Array's elements, when every index below its length is an own data
    /// property; `None` otherwise (a hole, an accessor, not an Array). Runs
    /// no code.
    fn dense_array_values(&mut self, object: &ObjectRef) -> JsResult<Option<Vec<Value>>>;
    /// A plain object's own data properties shown to `visit` one at a time,
    /// strings borrowed and callables marked with no handle; `None` when it
    /// is not a plain object, `Some(false)` when `visit` stopped. Runs no
    /// code.
    fn visit_plain_own_data(&mut self, object: &ObjectRef, prototype: Option<&ObjectRef>, visit: &mut dyn FnMut(OwnDataRef<'_>) -> bool) -> JsResult<Option<bool>>;
    /// [`Js::visit_plain_own_data`] with each key's text borrowed from the
    /// heap, no key lifted; `None` also for an object with a symbol key.
    fn visit_plain_own_text(&mut self, object: &ObjectRef, prototype: Option<&ObjectRef>, visit: &mut dyn FnMut(OwnTextRef<'_>) -> bool) -> JsResult<Option<bool>>;
    /// An Array's elements shown to `visit` one at a time, strings borrowed
    /// and callables marked with no handle; `None` unless it is an Array in
    /// its dense form with no hole, `Some(false)` when `visit` stopped.
    /// Runs no code.
    fn visit_dense_array(&mut self, object: &ObjectRef, visit: &mut dyn FnMut(DataRef<'_>) -> bool) -> JsResult<Option<bool>>;

    // ---- conversions and printing ----

    /// `ToString(value)`.
    fn to_js_string(&mut self, value: &Value) -> JsResult<JsString>;
    /// `ToNumber(value)`.
    fn to_number(&mut self, value: &Value) -> JsResult<f64>;
    /// QuickJS's `JS_DetachArrayBuffer`: detaches an ArrayBuffer; anything
    /// else is ignored.
    fn detach_array_buffer(&mut self, value: &Value) -> JsResult<()>;
    /// `typeof value`.
    fn type_of(&mut self, value: &Value) -> JsResult<String>;
    /// QuickJS's `JS_PrintValue`: what `print` and an uncaught-exception dump
    /// show. Runs no JavaScript (no accessor, trap or coercion).
    fn print_value(&mut self, value: &Value) -> JsResult<String>;
    /// `print_value` as the bytes QuickJS writes: a lone surrogate of a raw
    /// name, message or stack as its own three bytes (WTF-8) instead of
    /// U+FFFD.
    fn qjs_print_value_bytes(&mut self, value: &Value) -> JsResult<Vec<u8>>;

    // ---- symbols ----

    fn new_symbol(&mut self, description: Option<JsString>) -> JsResult<SymbolRef>;
    fn symbol_description(&mut self, symbol: &SymbolRef) -> JsResult<Option<JsString>>;
    fn well_known_symbol(&mut self, symbol: WellKnownSymbol) -> JsResult<SymbolRef>;

    // ---- promises ----

    /// A promise's state and result; `None` when `promise` is not one.
    fn promise_snapshot(&mut self, promise: &ObjectRef) -> JsResult<Option<PromiseSnapshot>>;
    /// `NewPromiseCapability(%Promise%)`: a pending promise and its
    /// resolving functions.
    fn new_promise(&mut self) -> JsResult<PromiseCapability>;
    /// `promise.then(on_fulfilled, on_rejected)` with host functions; the
    /// promise `then` returns.
    fn promise_then(&mut self, promise: &ObjectRef, on_fulfilled: impl HostFunction<Raw>, on_rejected: impl HostFunction<Raw>) -> JsResult<ObjectRef>;

    // ---- buffers ----

    /// A new `ArrayBuffer` holding a copy of `bytes`.
    fn new_array_buffer(&mut self, bytes: &[u8]) -> JsResult<ObjectRef>;
    /// A fixed-length `ArrayBuffer` that borrows static data, such as
    /// `include_bytes!("asset.bin")`. Its first non-empty write makes one
    /// heap-backed copy shared by all views of this buffer. If the copy
    /// fails, the backing stays intact and the caller receives
    /// [`RuntimeError::OutOfMemory`].
    fn new_static_array_buffer(&mut self, bytes: &'static [u8]) -> JsResult<ObjectRef>;
    /// A buffer's length in bytes; `None` for a detached buffer or another
    /// object.
    fn array_buffer_len(&mut self, buffer: &ObjectRef) -> JsResult<Option<usize>>;
    /// A copy of a buffer's bytes (`ArrayBuffer` or `SharedArrayBuffer`);
    /// a detached buffer or another object throws a `TypeError`.
    fn array_buffer_to_vec(&mut self, buffer: &ObjectRef) -> JsResult<Vec<u8>>;
    /// Calls `f` with a buffer's bytes, borrowed in place for an
    /// `ArrayBuffer` and copied first for a `SharedArrayBuffer`. `f` runs
    /// inside the engine's borrow, so it cannot call the engine.
    fn with_array_buffer_bytes[R](&mut self, buffer: &ObjectRef, f: impl FnOnce(&[u8]) -> R) -> JsResult<R>;
    /// Writes `data` into a buffer at `offset`: a `TypeError` for a
    /// detached buffer or another object, a `RangeError` past its end.
    fn write_array_buffer(&mut self, buffer: &ObjectRef, offset: usize, data: &[u8]) -> JsResult<()>;
    /// A typed array's kind, buffer, byte offset and current length; `None`
    /// for anything but a typed array (a `DataView` included).
    fn typed_array_view(&mut self, array: &ObjectRef) -> JsResult<Option<TypedArrayView>>;
    /// `new <Kind>Array(buffer, byte_offset, length)`; without `length` the
    /// view tracks a resizable buffer's length.
    fn new_typed_array(&mut self, kind: TypedArrayKind, buffer: &ObjectRef, byte_offset: usize, length: Option<usize>) -> JsResult<ObjectRef>;

    // ---- intrinsics ----

    fn global_object(&mut self) -> JsResult<ObjectRef>;
    fn object_prototype(&mut self) -> JsResult<ObjectRef>;
    fn array_prototype(&mut self) -> JsResult<ObjectRef>;
    fn function_prototype(&mut self) -> JsResult<ObjectRef>;
    fn iterator_prototype(&mut self) -> JsResult<ObjectRef>;
    fn string_iterator_prototype(&mut self) -> JsResult<ObjectRef>;
    fn number_prototype(&mut self) -> JsResult<ObjectRef>;
    fn boolean_prototype(&mut self) -> JsResult<ObjectRef>;
    fn string_prototype(&mut self) -> JsResult<ObjectRef>;
    fn symbol_prototype(&mut self) -> JsResult<ObjectRef>;
    fn bigint_prototype(&mut self) -> JsResult<ObjectRef>;
    fn function_constructor(&mut self) -> JsResult<CallableRef>;

    // ---- errors ----

    /// A new native error object (not thrown).
    fn new_native_error(&mut self, kind: NativeErrorKind, message: &str) -> JsResult<Value>;

    // ---- hosts ----

    /// qjs's `print` and `console.log`, `scriptArgs`, and under `std` its
    /// `load` and `read`.
    fn install_qjs_helpers(&mut self, helpers: &QjsHelpers) -> JsResult<()>;
    /// A `performance` global as the High Resolution Time standard has it:
    /// `now()` in fractional milliseconds on a monotonic clock and
    /// `timeOrigin`, the host clock's epoch time at which `now()` reads 0.
    fn install_performance(&mut self) -> JsResult<()>;

    // ---- host functions and host objects ----

    /// A function whose body is `function`: a closure over a [`Scope`]
    /// (`|scope: &mut Scope<'_>| …`), named and shaped by `options`.
    fn new_function[Args](&mut self, options: FunctionOptions, function: impl HostFunction<Args>) -> JsResult<CallableRef>;
    /// [`Js::new_function`] defined on `target` as `name`, writable and
    /// configurable, not enumerable, as QuickJS's
    /// `JS_SetPropertyFunctionList` defines a method.
    fn define_function[Args](&mut self, target: &ObjectRef, name: &str, length: u32, function: impl HostFunction<Args>) -> JsResult<CallableRef>;
    /// An object inheriting from `prototype` (`None` for null) holding
    /// `value`, which drops when the object is collected.
    fn new_host_object[T: 'static](&mut self, value: T, prototype: Option<&ObjectRef>) -> JsResult<ObjectRef>;
    /// [`Js::new_host_object`] for a value that holds `bytes` outside the
    /// heap (a tensor's storage, a native buffer): its external bytes,
    /// which count toward the collector's trigger and the heap cap as the
    /// heap's own bytes do, so a script that makes many such objects
    /// collects as often as one that makes as many bytes of arrays. Past
    /// the cap, after a collection, the call fails with
    /// [`RuntimeError::OutOfMemory`] (in a host function, the script's
    /// catchable `InternalError: out of memory`). The bytes leave
    /// [`Runtime::external_bytes`](super::Runtime::external_bytes) when the
    /// object is collected.
    fn new_host_object_sized[T: 'static](&mut self, value: T, prototype: Option<&ObjectRef>, bytes: usize) -> JsResult<ObjectRef>;
    /// The external bytes of a host object ([`Js::new_host_object_sized`];
    /// 0 for one [`Js::new_host_object`] made); `None` for any other
    /// object, a host exotic object included.
    fn host_object_size(&mut self, object: &ObjectRef) -> JsResult<Option<usize>>;
    /// Sets the external bytes of a host object, as when its value grows or
    /// releases its storage; `false`, changing nothing, for any other
    /// object. Growth counts toward the trigger, which may collect, and
    /// past the cap, after a collection, fails with
    /// [`RuntimeError::OutOfMemory`], leaving the size as it was.
    fn set_host_object_size(&mut self, object: &ObjectRef, bytes: usize) -> JsResult<bool>;
    /// The value a host object or a host exotic object holds; `None` for
    /// an ordinary object or a value of another type.
    fn host_data[T: 'static](&mut self, object: &ObjectRef) -> JsResult<Option<Rc<T>>>;
    /// The host datum of `object[key]` (a `[[Get]]`, which may run a
    /// getter), with no handle made for the property's value; `None` when
    /// the value is no host object of type `T`.
    fn property_host_data[T: 'static](&mut self, object: &ObjectRef, key: &PropertyKey) -> JsResult<Option<Rc<T>>>;

    // ---- host exotic objects ----

    /// Registers `class`, whose hooks are the internal methods of the
    /// objects made with the returned [`HostClass`]. A class lives as long
    /// as the runtime; register it once.
    fn register_exotic_class[C: ExoticClass](&mut self, class: C) -> JsResult<HostClass<C>>;
    /// An object of `class` inheriting from `prototype` (`None` for null)
    /// holding `value` ([`Js::host_data`]), which drops when the object is
    /// collected. Its property operations run the class's hooks, and no
    /// inline cache fills for it or through it.
    fn new_host_exotic[C: ExoticClass](&mut self, value: C::Data, class: &HostClass<C>, prototype: Option<&ObjectRef>) -> JsResult<ObjectRef>;
}
