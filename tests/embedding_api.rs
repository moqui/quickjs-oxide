//! The embedding API: every method through the public surface.

#[path = "embedding_api/heap_limits.rs"]
mod heap_limits;
#[path = "embedding_api/lazy_builtins.rs"]
mod lazy_builtins;
#[path = "embedding_api/typed_array_fast_access.rs"]
mod typed_array_fast_access;

use std::cell::RefCell;
use std::rc::Rc;

use quickjs_oxide::engine::api::core::{
    AccessorValue, CompleteOrdinaryPropertyDescriptor, Context, CoreValue, DescriptorField,
    GcPolicy, HeapLimits, Host, JsBigInt, JsString, ModuleImportAttributes, ModuleLoader,
    ModuleScope, ModuleSource, NativeErrorKind, OrdinaryPropertyDescriptor, PendingJobOutcome,
    PromiseState, QjsHelpers, RejectionEvent, Runtime, RuntimeError, RuntimeOptions, Stream, Value,
    WellKnownSymbol,
};

fn runtime() -> (Runtime, Context) {
    let runtime = Runtime::new();
    let context = runtime.context();
    (runtime, context)
}

/// The printed value `result` threw.
fn thrown<T: std::fmt::Debug>(context: &Context, result: Result<T, RuntimeError>) -> String {
    match result {
        Err(RuntimeError::Exception(exception)) => {
            context.runtime().print_value(&exception).unwrap()
        }
        other => panic!("not an exception: {other:?}"),
    }
}

#[test]
fn eval_returns_completion_values_of_every_kind() {
    let (_, context) = runtime();
    assert_eq!(context.eval("1 + 2").unwrap(), Value::Int(3));
    assert_eq!(context.eval("0.5").unwrap(), Value::Float(0.5));
    assert_eq!(
        context.eval("'a' + 'b'").unwrap(),
        Value::String(JsString::from_static("ab"))
    );
    assert_eq!(context.eval("true").unwrap(), Value::Bool(true));
    assert_eq!(context.eval("null").unwrap(), Value::Null);
    assert_eq!(context.eval("void 0").unwrap(), Value::Undefined);
    assert_eq!(
        context.eval("2n ** 70n").unwrap(),
        Value::BigInt(JsBigInt::parse_js_string("1180591620717411303424").unwrap())
    );
    assert!(matches!(
        context.eval("Symbol('s')").unwrap(),
        Value::Symbol(_)
    ));
    assert!(matches!(context.eval("({})").unwrap(), Value::Object(_)));
    // Declarations persist between scripts of the one realm.
    context.eval("var x = 41; let y = 1;").unwrap();
    assert_eq!(context.eval("x + y").unwrap(), Value::Int(42));
}

#[test]
fn errors_carry_the_thrown_value() {
    let (_, context) = runtime();
    let result = context.eval("null.x");
    assert!(
        thrown(&context, result)
            .starts_with("TypeError: cannot read property 'x' of null\n    at <eval> (<input>")
    );
    // The value is the thrown one, whatever its type.
    assert_eq!(
        context.eval("throw 7"),
        Err(RuntimeError::Exception(Value::Int(7)))
    );
    // A syntax error is thrown with its location, as `JS_Eval` throws it.
    let result = context.eval_with_filename("var x = ;", "f.js");
    assert_eq!(
        thrown(&context, result),
        "SyntaxError: unexpected token in expression: ';'\n    at f.js:1:9"
    );
    // A dropped feature (`with`) is an early SyntaxError.
    let result = context.eval("with ({}) {}");
    assert!(thrown(&context, result).starts_with("SyntaxError: with statements are not supported"));
}

#[test]
fn one_realm_per_runtime() {
    let runtime = Runtime::new();
    let first = runtime.new_context().unwrap();
    let second = Context::new(&runtime);
    first.eval("var shared = 7").unwrap();
    assert_eq!(second.eval("shared").unwrap(), Value::Int(7));
    assert_eq!(
        first.global_object().unwrap(),
        second.global_object().unwrap()
    );
    // Separate runtimes are isolated.
    let other = Runtime::new().context();
    assert_eq!(
        other.eval("typeof shared").unwrap(),
        Value::String(JsString::from_static("undefined"))
    );
}

#[test]
fn calls_construct_and_properties() {
    let (runtime, context) = runtime();
    let Value::Object(add) = context
        .eval("(function (a, b) { return this.base + a + b; })")
        .unwrap()
    else {
        panic!("a function");
    };
    let add = runtime.as_callable(&add).unwrap().expect("callable");
    let receiver = context.new_object().unwrap();
    let base = runtime.intern_property_key("base").unwrap();
    assert!(
        context
            .set_property(&receiver, &base, Value::Int(10))
            .unwrap()
    );
    assert_eq!(
        context
            .call(
                &add,
                Value::Object(receiver.clone()),
                &[Value::Int(1), Value::Int(2)]
            )
            .unwrap(),
        Value::Int(13)
    );
    let Value::Object(point) = context
        .eval("(class Point { constructor(x) { this.x = x; } })")
        .unwrap()
    else {
        panic!("a class");
    };
    let point = runtime.as_callable(&point).unwrap().unwrap();
    assert!(runtime.is_constructor(&point).unwrap());
    let Value::Object(instance) = context.construct(&point, &[Value::Int(5)]).unwrap() else {
        panic!("an instance");
    };
    let x = runtime.intern_property_key("x").unwrap();
    assert_eq!(context.get_property(&instance, &x).unwrap(), Value::Int(5));
    assert_eq!(
        runtime.get_prototype_of(&instance).unwrap(),
        Some(
            match context
                .get_property(&point, &runtime.intern_property_key("prototype").unwrap())
                .unwrap()
            {
                Value::Object(prototype) => prototype,
                _ => panic!("a prototype"),
            }
        )
    );
    // Not a constructor: a TypeError, as `new` throws.
    let Value::Object(arrow) = context.eval("() => 1").unwrap() else {
        panic!("an arrow function");
    };
    let arrow = runtime.as_callable(&arrow).unwrap().unwrap();
    assert!(!runtime.is_constructor(&arrow).unwrap());
    let result = context.construct(&arrow, &[]);
    assert!(thrown(&context, result).starts_with("TypeError"));
    // Descriptors.
    let object = context.new_object().unwrap();
    let key = runtime.intern_property_key("k").unwrap();
    assert!(
        context
            .define_own_property(
                &object,
                &key,
                &OrdinaryPropertyDescriptor::data(Value::Int(1), false, true, false)
            )
            .unwrap()
    );
    assert_eq!(
        context.get_own_property(&object, &key).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Data {
            value: Value::Int(1),
            writable: false,
            enumerable: true,
            configurable: false,
        })
    );
    assert!(!runtime.delete_property(&object, &key).unwrap());
    let getter = match context.eval("(function () { return 9; })").unwrap() {
        Value::Object(getter) => runtime.as_callable(&getter).unwrap().unwrap(),
        _ => panic!("a function"),
    };
    let accessor = runtime.intern_property_key("a").unwrap();
    assert!(
        context
            .define_own_property(
                &object,
                &accessor,
                &OrdinaryPropertyDescriptor {
                    get: DescriptorField::Present(AccessorValue::Callable(getter.clone())),
                    configurable: DescriptorField::Present(true),
                    ..OrdinaryPropertyDescriptor::new()
                },
            )
            .unwrap()
    );
    assert_eq!(
        context.get_property(&object, &accessor).unwrap(),
        Value::Int(9)
    );
    assert!(matches!(
        context.get_own_property(&object, &accessor).unwrap(),
        Some(CompleteOrdinaryPropertyDescriptor::Accessor {
            get: Some(_),
            set: None,
            ..
        })
    ));
    let keys = runtime.own_property_keys(&object).unwrap();
    assert_eq!(keys.len(), 2);
    assert_eq!(
        runtime.property_key_to_js_string(&keys[0]).unwrap(),
        JsString::from_static("k")
    );
    assert!(runtime.has_own_property(&object, &accessor).unwrap());
    assert!(runtime.delete_property(&object, &accessor).unwrap());
    // Arrays and indices.
    let array = context
        .new_array_from_values(vec![Value::Int(1), Value::Int(2)])
        .unwrap();
    assert!(runtime.is_array_object(&array).unwrap());
    let length = runtime.intern_property_key("length").unwrap();
    assert_eq!(
        context.get_property(&array, &length).unwrap(),
        Value::Int(2)
    );
    let one = runtime.intern_property_key("1").unwrap();
    assert_eq!(context.get_property(&array, &one).unwrap(), Value::Int(2));
}

#[test]
fn symbols_and_conversions() {
    let (runtime, context) = runtime();
    let symbol = runtime
        .new_symbol(Some(JsString::from_static("tag")))
        .unwrap();
    assert_eq!(
        runtime.symbol_description(&symbol).unwrap(),
        Some(JsString::from_static("tag"))
    );
    let iterator = runtime
        .well_known_symbol(WellKnownSymbol::Iterator)
        .unwrap();
    assert_eq!(
        context.eval("Symbol.iterator").unwrap(),
        Value::Symbol(iterator.clone())
    );
    let array = context.new_array().unwrap();
    assert!(matches!(
        context.get_property(&array, &iterator.into()).unwrap(),
        Value::Object(_)
    ));
    assert_eq!(
        context.to_js_string(&Value::Float(1.5)).unwrap(),
        JsString::from_static("1.5")
    );
    assert_eq!(
        context
            .to_number(&Value::String(JsString::from_static(" 12 ")))
            .unwrap(),
        12.0
    );
    assert_eq!(
        runtime
            .type_of(&context.eval("(function(){})").unwrap())
            .unwrap(),
        "function"
    );
    assert_eq!(
        runtime
            .print_value(
                &context
                    .eval("({a: [1, 'b'], m: new Map([[1, 2]])})")
                    .unwrap()
            )
            .unwrap(),
        "{ a: [ 1, \"b\" ], m: Map(1) { 1 => 2 } }"
    );
    assert!(Value::Float(f64::NAN).same_value(&Value::Float(f64::NAN)));
    assert!(!Value::Float(0.0).same_value(&Value::Float(-0.0)));
    assert!(Value::Int(1).strict_equal(&Value::Float(1.0)));
    let error = context
        .new_native_error(NativeErrorKind::Range, "bad")
        .unwrap();
    let Value::Object(error) = error else {
        panic!("an error")
    };
    assert!(runtime.is_error_object(&error).unwrap());
}

#[test]
fn jobs_promises_and_rejections() {
    let (runtime, context) = runtime();
    runtime.set_track_rejections(true).unwrap();
    let Value::Object(promise) = context.eval("var log = []; Promise.resolve(1).then(v => log.push(v)); Promise.reject(new Error('lost')); Promise.resolve(2)").unwrap() else {
        panic!("a promise");
    };
    assert!(runtime.is_job_pending().unwrap());
    let snapshot = runtime.promise_snapshot(&promise).unwrap().unwrap();
    assert_eq!(snapshot.state(), PromiseState::Fulfilled);
    assert_eq!(snapshot.result(), &Value::Int(2));
    assert_eq!(
        runtime.run_pending_job().unwrap(),
        PendingJobOutcome::Executed
    );
    runtime.run_jobs().unwrap();
    assert_eq!(runtime.run_pending_job().unwrap(), PendingJobOutcome::NoJob);
    assert_eq!(
        context.eval("log.join()").unwrap(),
        Value::String(JsString::from_static("1"))
    );
    let rejections = runtime.take_unhandled_rejections().unwrap();
    assert_eq!(rejections.len(), 1);
    assert!(
        runtime
            .print_value(&rejections[0].1)
            .unwrap()
            .starts_with("Error: lost")
    );
    // A handler attached later removes the rejection.
    context.eval("var p = Promise.reject(1)").unwrap();
    context.eval("p.catch(() => {})").unwrap();
    runtime.run_jobs().unwrap();
    assert!(runtime.take_unhandled_rejections().unwrap().is_empty());
    // A reaction that throws rejects its derived promise; the drain goes on.
    context
        .eval("Promise.resolve().then(() => { throw 0; })")
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(runtime.take_unhandled_rejections().unwrap().len(), 1);
}

#[derive(Default)]
struct Recorder {
    output: Rc<RefCell<String>>,
    events: Rc<RefCell<Vec<RejectionEvent>>>,
}

impl Host for Recorder {
    fn write(&mut self, _: Stream, text: &[u8]) {
        self.output
            .borrow_mut()
            .push_str(&String::from_utf8_lossy(text));
    }

    fn now_ms(&mut self) -> f64 {
        86_400_000.0
    }

    fn random_seed(&mut self) -> u64 {
        1
    }

    fn promise_rejection(&mut self, event: RejectionEvent, _: CoreValue) {
        self.events.borrow_mut().push(event);
    }
}

#[test]
fn the_host_receives_output_time_and_rejections() {
    let host = Recorder::default();
    let output = Rc::clone(&host.output);
    let events = Rc::clone(&host.events);
    let runtime = Runtime::with_host(host, RuntimeOptions::default());
    let context = runtime.context();
    context.install_qjs_helpers(&QjsHelpers::default()).unwrap();
    context
        .eval("print('hi', {a: 1}); console.log(Date.now())")
        .unwrap();
    assert_eq!(*output.borrow(), "hi { a: 1 }\n86400000\n");
    context
        .eval("var q = Promise.reject(0); q.then(undefined, () => {})")
        .unwrap();
    assert_eq!(
        *events.borrow(),
        [RejectionEvent::Rejected, RejectionEvent::Handled]
    );
    // The seed comes from the host: the same sequence twice.
    let first = Runtime::with_host(Recorder::default(), RuntimeOptions::default())
        .context()
        .eval("Math.random()")
        .unwrap();
    let second = Runtime::with_host(Recorder::default(), RuntimeOptions::default())
        .context()
        .eval("Math.random()")
        .unwrap();
    assert_eq!(first, second);
}

#[test]
fn partial_hosts_keep_the_process_file_service() {
    let path = std::env::temp_dir().join(format!(
        "oxide-host-default-file-{}.txt",
        std::process::id()
    ));
    std::fs::write(&path, "process file contents\n").unwrap();
    let runtime = Runtime::with_host(Recorder::default(), RuntimeOptions::default());
    let context = runtime.context();
    context
        .install_qjs_helpers(&QjsHelpers {
            std: true,
            ..QjsHelpers::default()
        })
        .unwrap();
    let result = context.eval(&format!("read({:?})", path.to_string_lossy()));
    std::fs::remove_file(path).unwrap();
    assert_eq!(
        result.unwrap(),
        Value::String(JsString::from_static("process file contents\n"))
    );
}

#[test]
fn collection_and_performance_use_their_own_host_clocks() {
    use quickjs_oxide::engine::api::core::Monotonic;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static TICKS: AtomicU64 = AtomicU64::new(0);
    fn now_ns() -> u64 {
        TICKS.fetch_add(100, Ordering::Relaxed)
    }
    struct Clocks;
    impl Host for Clocks {
        fn monotonic(&mut self) -> Monotonic {
            Monotonic::new(now_ns)
        }

        fn performance_now_ms(&mut self) -> f64 {
            123.75
        }
    }

    let runtime = Runtime::with_host(
        Clocks,
        RuntimeOptions {
            min_heap: 0,
            ..RuntimeOptions::default()
        },
    );
    let context = runtime.context();
    context.install_qjs_helpers(&QjsHelpers::default()).unwrap();
    assert_eq!(
        context.eval("performance.now()").unwrap(),
        Value::Float(123.75)
    );
    let before = runtime.gc_stats().unwrap();
    assert!(before.collections > 0);
    assert_eq!(
        before.total_pause,
        Duration::from_nanos(before.collections * 100)
    );
    runtime.run_gc().unwrap();
    let after = runtime.gc_stats().unwrap();
    assert_eq!(after.collections - before.collections, 1);
    assert_eq!(
        after.total_pause - before.total_pause,
        Duration::from_nanos(100)
    );
}

#[cfg(feature = "test262-host")]
#[test]
fn spawned_agents_keep_blocking_wait_support() {
    use quickjs_oxide::engine::api::core::{SystemHost, test262::Worker};

    let mut worker = Worker::new(true, Box::new(SystemHost.into_core())).unwrap();
    let script = worker
        .compile_script(
            r#"$262.agent.start(`
                const values = new Int32Array(new SharedArrayBuffer(4));
                $262.agent.report(Atomics.wait(values, 0, 0, 0));
            `);"#,
            "agent-wait.js",
        )
        .unwrap();
    worker.run_script(script).unwrap();
    worker.join_agents();
    let report = worker
        .compile_script("print($262.agent.getReport())", "agent-report.js")
        .unwrap();
    worker.run_script(report).unwrap();
    assert_eq!(worker.take_print_log(), ["timed-out"]);
}

struct Files;

impl ModuleLoader for Files {
    fn load(
        &mut self,
        scope: &mut ModuleScope<'_>,
        name: &str,
        attributes: &ModuleImportAttributes,
    ) -> Result<ModuleSource, Value> {
        let json = attributes.effective().is_some();
        match name {
            "dep.js" => Ok(ModuleSource::source("export const answer = 42;")),
            "meta.js" => Ok(ModuleSource::Source {
                text: b"export const url = import.meta.url;".to_vec(),
                import_meta: vec![(
                    "url".into(),
                    Value::String(JsString::from_static("file:///meta.js")),
                )],
            }),
            "data.json" if json => Ok(ModuleSource::Json(b"{\"n\": 1}".to_vec())),
            "data.json5" => Ok(ModuleSource::Json5(
                b"{n: +2, /* c */ 'm': [0x10,],}".to_vec(),
            )),
            "compiled.js" => scope
                .compile_module("compiled.js", b"export default 'via scope';", Vec::new())
                .map(ModuleSource::Compiled),
            "broken.js" => scope
                .compile_module("broken.js", b"export let = ;", Vec::new())
                .map(ModuleSource::Compiled),
            _ => Err(scope
                .new_native_error(
                    NativeErrorKind::Reference,
                    &format!("could not load module filename '{name}'"),
                )
                .unwrap()),
        }
    }
}

fn run_module(context: &mut Context, source: &str) -> Result<Value, String> {
    let runtime = context.runtime().clone();
    let module = context
        .compile_module_bytes_with_filename(source.as_bytes(), "main.js")
        .map_err(|error| thrown::<()>(context, Err(error)))?;
    let promise = match context.execute_module(&module) {
        Ok(Value::Object(promise)) => promise,
        Ok(other) => panic!("not a promise: {other:?}"),
        Err(error) => return Err(thrown::<()>(context, Err(error))),
    };
    runtime.run_jobs().unwrap();
    let snapshot = runtime.promise_snapshot(&promise).unwrap().unwrap();
    match snapshot.state() {
        PromiseState::Fulfilled => Ok(snapshot.result().clone()),
        PromiseState::Rejected => Err(runtime.print_value(snapshot.result()).unwrap()),
        PromiseState::Pending => Err("pending".into()),
    }
}

#[test]
fn modules_load_through_the_loader_and_its_scope() {
    let (runtime, mut context) = runtime();
    runtime.set_module_loader(Files).unwrap();
    run_module(
        &mut context,
        "import { answer } from './dep.js'; import { url } from 'meta.js'; \
         import data from 'data.json' with { type: 'json' }; import five from 'data.json5'; \
         import compiled from 'compiled.js'; \
         globalThis.result = [answer, url, data.n, five.n, five.m[0], compiled].join();",
    )
    .unwrap();
    assert_eq!(
        context.eval("result").unwrap(),
        Value::String(JsString::from_static("42,file:///meta.js,1,2,16,via scope"))
    );
    // The loader's error is thrown as it made it.
    let error = run_module(&mut context, "import 'missing.js';").unwrap_err();
    assert!(
        error.starts_with("ReferenceError: could not load module filename 'missing.js'"),
        "{error}"
    );
    let error = run_module(&mut context, "import 'broken.js';").unwrap_err();
    assert!(error.starts_with("SyntaxError"), "{error}");
    // `import()` goes through the same loader.
    context
        .eval("import('./dep.js').then(m => globalThis.dynamic = m.answer)")
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("dynamic").unwrap(), Value::Int(42));
}

#[test]
fn failed_module_loads_do_not_leave_half_built_records_reachable() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let source = match name {
                "star.mjs" => "export * from 'missing:mod';",
                "indirect.mjs" => "export { x } from 'missing:mod';",
                "reexport.mjs" => "import { x } from 'missing:mod'; export { x };",
                "namespace.mjs" => "export * as ns from 'missing:mod';",
                "import_binding.mjs" => "import { x } from 'missing:mod'; export const y = x;",
                "side_effect.mjs" => "import 'missing:mod';",
                "cycle_a.mjs" => "import './cycle_c.mjs'; export * from 'missing:mod';",
                "cycle_c.mjs" => "export * from './cycle_a.mjs';",
                "with_good_sibling.mjs" => "import './good.mjs'; export * from 'missing:mod';",
                "retry.mjs" => "export * from 'late.mjs';",
                _ => {
                    return Err(scope
                        .new_native_error(
                            NativeErrorKind::Reference,
                            &format!("could not load '{name}'"),
                        )
                        .unwrap());
                }
            };
            Ok(ModuleSource::source(source))
        }
    }

    let (runtime, mut context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    context
        .define_module("good.mjs", vec![("answer".into(), Value::Int(42))])
        .unwrap();

    // Every failing import form must reject on both the first and second attempt
    // instead of panicking or silently resolving an empty namespace.
    for specifier in [
        "./star.mjs",
        "./indirect.mjs",
        "./reexport.mjs",
        "./namespace.mjs",
        "./import_binding.mjs",
        "./side_effect.mjs",
    ] {
        let script = format!(
            "globalThis.log = [];\n\
             try {{ await import('{specifier}'); log.push('ok1'); }} catch (e) {{ log.push('err1:' + e.message); }}\n\
             try {{ await import('{specifier}'); log.push('ok2'); }} catch (e) {{ log.push('err2:' + e.message); }}"
        );
        run_module(&mut context, &script).unwrap();
        assert_eq!(
            context.eval("log.join('|')").unwrap(),
            string("err1:could not load 'missing:mod'|err2:could not load 'missing:mod'"),
            "specifier {specifier}"
        );
    }

    // A cyclic sibling that referenced the failing module must also be evicted
    // so importing it later does not traverse a half-built record.
    run_module(
        &mut context,
        "globalThis.cycleLog = [];\n\
         try { await import('./cycle_a.mjs'); cycleLog.push('ok-a'); } catch (e) { cycleLog.push('a:' + e.message); }\n\
         try { await import('./cycle_c.mjs'); cycleLog.push('ok-c'); } catch (e) { cycleLog.push('c:' + e.message); }",
    )
    .unwrap();
    assert_eq!(
        context.eval("cycleLog.join('|')").unwrap(),
        string("a:could not load 'missing:mod'|c:could not load 'missing:mod'")
    );

    // An independent valid sibling loaded before the failure remains intact.
    run_module(
        &mut context,
        "globalThis.siblingLog = [];\n\
         try { await import('./with_good_sibling.mjs'); } catch (e) { siblingLog.push(e.message); }\n\
         const good = await import('./good.mjs');\n\
         siblingLog.push(String(good.answer));",
    )
    .unwrap();
    assert_eq!(
        context.eval("siblingLog.join('|')").unwrap(),
        string("could not load 'missing:mod'|42")
    );

    // A previously failed module succeeds once its missing dependency becomes available.
    run_module(
        &mut context,
        "globalThis.retryFirst = '';\n\
         try { await import('./retry.mjs'); } catch (e) { retryFirst = e.message; }",
    )
    .unwrap();
    assert_eq!(
        context.eval("retryFirst").unwrap(),
        string("could not load 'late.mjs'")
    );
    context
        .define_module("late.mjs", vec![("value".into(), Value::Int(7))])
        .unwrap();
    run_module(
        &mut context,
        "const mod = await import('./retry.mjs'); globalThis.retrySecond = mod.value;",
    )
    .unwrap();
    assert_eq!(context.eval("retrySecond").unwrap(), Value::Int(7));

    // Retrying a precompiled entry with the same ModuleBytecodeRef preserves
    // the entry after a dependency load failure.
    let entry = context
        .compile_module_with_filename(
            "import { answer } from 'late_entry.mjs'; globalThis.precompiledRetry = answer;",
            "precompiled_entry.mjs",
        )
        .unwrap();
    let first_attempt = context.execute_module(&entry).map(|_| ());
    let first_error = thrown::<()>(&context, first_attempt);
    assert!(
        first_error.contains("could not load 'late_entry.mjs'"),
        "{first_error}"
    );
    context
        .define_module("late_entry.mjs", vec![("answer".into(), Value::Int(99))])
        .unwrap();
    let Value::Object(promise) = context.execute_module(&entry).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    runtime.run_jobs().unwrap();
    assert_eq!(
        runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
        PromiseState::Fulfilled
    );
    assert_eq!(context.eval("precompiledRetry").unwrap(), Value::Int(99));
}

#[test]
fn failed_transitive_star_reexports_and_normalize_errors_evict_cleanly() {
    use std::cell::Cell;

    struct ChainLoader {
        allow_blocked: Rc<Cell<bool>>,
    }

    impl ModuleLoader for ChainLoader {
        fn normalize(
            &mut self,
            scope: &mut ModuleScope<'_>,
            _referrer: &str,
            specifier: &str,
            _: &ModuleImportAttributes,
        ) -> Result<String, Value> {
            if specifier == "blocked:spec" {
                if self.allow_blocked.get() {
                    return Ok("allowed.mjs".into());
                }
                return Err(scope
                    .new_native_error(
                        NativeErrorKind::Reference,
                        "blocked specifier 'blocked:spec'",
                    )
                    .unwrap());
            }
            Ok(specifier.strip_prefix("./").unwrap_or(specifier).to_owned())
        }

        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let source = match name {
                "chain_root.mjs" => "export * from './chain_mid.mjs';",
                "chain_mid.mjs" => "export * from './chain_leaf.mjs';",
                "chain_leaf.mjs" => "export * from 'missing:leaf';",
                "norm_parent.mjs" => "export * from 'blocked:spec';",
                "allowed.mjs" => "export const ok = 321;",
                _ => {
                    return Err(scope
                        .new_native_error(
                            NativeErrorKind::Reference,
                            &format!("could not load '{name}'"),
                        )
                        .unwrap());
                }
            };
            Ok(ModuleSource::source(source))
        }
    }

    let allow_blocked = Rc::new(Cell::new(false));
    let (runtime, mut context) = runtime();
    runtime
        .set_module_loader(ChainLoader {
            allow_blocked: Rc::clone(&allow_blocked),
        })
        .unwrap();

    // A multi-hop `export *` chain whose leaf dependency fails must evict every
    // ancestor record so retrying any link rejects cleanly until the leaf exists.
    run_module(
        &mut context,
        "globalThis.chainLog = [];\n\
         for (const spec of ['./chain_root.mjs', './chain_mid.mjs', './chain_leaf.mjs', './chain_root.mjs']) {\n\
           try { await import(spec); chainLog.push('ok:' + spec); }\n\
           catch (e) { chainLog.push(spec + ':' + e.message); }\n\
         }",
    )
    .unwrap();
    assert_eq!(
        context.eval("chainLog.join('|')").unwrap(),
        string(
            "./chain_root.mjs:could not load 'missing:leaf'|\
             ./chain_mid.mjs:could not load 'missing:leaf'|\
             ./chain_leaf.mjs:could not load 'missing:leaf'|\
             ./chain_root.mjs:could not load 'missing:leaf'"
        )
    );
    context
        .define_module("missing:leaf", vec![("deep".into(), Value::Int(55))])
        .unwrap();
    run_module(
        &mut context,
        "const mod = await import('./chain_root.mjs'); globalThis.chainValue = mod.deep;",
    )
    .unwrap();
    assert_eq!(context.eval("chainValue").unwrap(), Value::Int(55));

    // A failure thrown from `ModuleLoader::normalize` must also evict the
    // half-built parent record and allow a later retry to succeed.
    run_module(
        &mut context,
        "globalThis.normLog = [];\n\
         try { await import('./norm_parent.mjs'); normLog.push('ok1'); } catch (e) { normLog.push('err1:' + e.message); }\n\
         try { await import('./norm_parent.mjs'); normLog.push('ok2'); } catch (e) { normLog.push('err2:' + e.message); }",
    )
    .unwrap();
    assert_eq!(
        context.eval("normLog.join('|')").unwrap(),
        string("err1:blocked specifier 'blocked:spec'|err2:blocked specifier 'blocked:spec'")
    );
    allow_blocked.set(true);
    run_module(
        &mut context,
        "const mod = await import('./norm_parent.mjs'); globalThis.normValue = mod.ok;",
    )
    .unwrap();
    assert_eq!(context.eval("normValue").unwrap(), Value::Int(321));
}

#[test]
fn evicted_failed_module_records_are_collected_by_gc() {
    use std::cell::Cell;

    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    struct SentinelLoader {
        root_dropped: Rc<Cell<bool>>,
        cycle_dropped: Rc<Cell<bool>>,
        sibling_dropped: Rc<Cell<bool>>,
    }

    impl ModuleLoader for SentinelLoader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let (text, flag) = match name {
                "gc_root.mjs" => (
                    "void import.meta; import './gc_sibling.mjs'; import './gc_cycle.mjs'; export * from 'missing:gc';",
                    &self.root_dropped,
                ),
                "gc_cycle.mjs" => (
                    "void import.meta; export * from './gc_root.mjs';",
                    &self.cycle_dropped,
                ),
                "gc_sibling.mjs" => (
                    "void import.meta; export const kept = 1;",
                    &self.sibling_dropped,
                ),
                _ => {
                    return Err(scope
                        .new_native_error(
                            NativeErrorKind::Reference,
                            &format!("could not load '{name}'"),
                        )
                        .unwrap());
                }
            };
            let sentinel = scope
                .new_host_object(DropFlag(Rc::clone(flag)), None)
                .map_err(|_| Value::Undefined)?;
            Ok(ModuleSource::Source {
                text: text.as_bytes().to_vec(),
                import_meta: vec![("sentinel".into(), Value::Object(sentinel))],
            })
        }
    }

    let root_dropped = Rc::new(Cell::new(false));
    let cycle_dropped = Rc::new(Cell::new(false));
    let sibling_dropped = Rc::new(Cell::new(false));

    let (runtime, mut context) = runtime();
    runtime
        .set_module_loader(SentinelLoader {
            root_dropped: Rc::clone(&root_dropped),
            cycle_dropped: Rc::clone(&cycle_dropped),
            sibling_dropped: Rc::clone(&sibling_dropped),
        })
        .unwrap();

    run_module(
        &mut context,
        "globalThis.gcLoadErr = '';\n\
         try { await import('./gc_root.mjs'); } catch (e) { gcLoadErr = e.message; }",
    )
    .unwrap();
    assert_eq!(
        context.eval("gcLoadErr").unwrap(),
        string("could not load 'missing:gc'")
    );

    runtime.run_gc().unwrap();
    assert!(
        root_dropped.get(),
        "failed root module record stayed rooted after eviction"
    );
    assert!(
        cycle_dropped.get(),
        "evicted cyclic sibling module record stayed rooted after eviction"
    );
    assert!(
        !sibling_dropped.get(),
        "independent valid sibling module record should remain rooted"
    );
}

#[test]
fn preloaded_import_meta_values_are_released_once_module_loads() {
    use std::cell::Cell;

    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let (runtime, context) = runtime();

    // Direct load: deleting `import.meta.hold` allows GC to collect the host
    // object once the module is cached in the core and the handle is dropped.
    let direct_dropped = Rc::new(Cell::new(false));
    let direct_hold = context
        .new_host_object(DropFlag(Rc::clone(&direct_dropped)), None)
        .unwrap();
    let direct = context
        .compile_module_bytes_with_import_meta(
            b"delete import.meta.hold;",
            "direct_release_meta.mjs",
            vec![("hold".into(), Value::Object(direct_hold))],
        )
        .unwrap();
    let Value::Object(promise) = context.execute_module(&direct).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    runtime.run_jobs().unwrap();
    assert_eq!(
        runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
        PromiseState::Fulfilled
    );
    drop(promise);
    drop(direct);
    runtime.run_gc().unwrap();
    assert!(
        direct_dropped.get(),
        "preloaded import.meta value stayed rooted after the module loaded"
    );

    // Failed load followed by retry: the preloaded entry stays alive across the
    // failed attempt, then releases its `import.meta` values once retry succeeds.
    let retry_dropped = Rc::new(Cell::new(false));
    let retry_hold = context
        .new_host_object(DropFlag(Rc::clone(&retry_dropped)), None)
        .unwrap();
    let retry = context
        .compile_module_bytes_with_import_meta(
            b"import { ok } from 'late_release.mjs'; delete import.meta.hold; globalThis.releaseRetry = ok;",
            "retry_release_meta.mjs",
            vec![("hold".into(), Value::Object(retry_hold))],
        )
        .unwrap();
    let first_attempt = context.execute_module(&retry).map(|_| ());
    let first_error = thrown::<()>(&context, first_attempt);
    assert!(
        first_error.contains("could not load module filename 'late_release.mjs'"),
        "{first_error}"
    );
    runtime.run_gc().unwrap();
    assert!(
        !retry_dropped.get(),
        "preloaded entry should stay alive until retry succeeds"
    );

    context
        .define_module("late_release.mjs", vec![("ok".into(), Value::Int(123))])
        .unwrap();
    let Value::Object(promise) = context.execute_module(&retry).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    runtime.run_jobs().unwrap();
    assert_eq!(
        runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
        PromiseState::Fulfilled
    );
    assert_eq!(context.eval("releaseRetry").unwrap(), Value::Int(123));
    drop(promise);
    drop(retry);
    runtime.run_gc().unwrap();
    assert!(
        retry_dropped.get(),
        "preloaded import.meta value stayed rooted after retry succeeded"
    );
}

#[test]
fn async_module_order_is_shared_across_interleaved_graphs() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let source = match name {
                "shared.js" => {
                    "await new Promise(resolve => { globalThis.release = resolve; }); \
                     order.push('shared');"
                }
                "left.js" => {
                    "import 'shared.js'; order.push('left-start'); \
                     await 0; order.push('left-end');"
                }
                "right.js" => "import 'shared.js'; order.push('right');",
                _ => {
                    return Err(scope
                        .new_native_error(NativeErrorKind::Reference, name)
                        .unwrap());
                }
            };
            Ok(ModuleSource::source(source))
        }
    }
    let (runtime, context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    context.eval("globalThis.order = []").unwrap();
    let left = context
        .compile_module_with_filename("import 'left.js'; order.push('root-a');", "root-a.js")
        .unwrap();
    let right = context
        .compile_module_with_filename("import 'right.js'; order.push('root-b');", "root-b.js")
        .unwrap();
    let Value::Object(left) = context.execute_module(&left).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    let Value::Object(right) = context.execute_module(&right).unwrap() else {
        panic!("module evaluation did not return a promise");
    };
    // Another runtime can evaluate and drain its graph while both remain pending.
    let other = Runtime::new();
    let mut other_context = other.new_context().unwrap();
    run_module(&mut other_context, "await 0; globalThis.done = 42;").unwrap();
    assert_eq!(other_context.eval("done").unwrap(), Value::Int(42));
    assert_eq!(context.eval("order.join()").unwrap(), string(""));
    context.eval("release()").unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(
        context.eval("order.join()").unwrap(),
        string("shared,left-start,right,root-b,left-end,root-a")
    );
    for promise in [left, right] {
        assert_eq!(
            runtime.promise_snapshot(&promise).unwrap().unwrap().state(),
            PromiseState::Fulfilled
        );
    }
}

struct Reentrant(Runtime);

impl ModuleLoader for Reentrant {
    fn load(
        &mut self,
        scope: &mut ModuleScope<'_>,
        _: &str,
        _: &ModuleImportAttributes,
    ) -> Result<ModuleSource, Value> {
        // Re-entering the API without the scope is an error, not a panic.
        assert_eq!(self.0.context().eval("1"), Err(RuntimeError::Reentered));
        // A value cloned and dropped inside the callback.
        let object = Value::Object(scope.new_object().unwrap());
        let copy = object.clone();
        drop(object);
        drop(copy);
        Ok(ModuleSource::source("export default 1;"))
    }
}

#[test]
fn reentry_from_a_callback_is_an_error_and_values_drop_later() {
    let (runtime, mut context) = runtime();
    runtime
        .set_module_loader(Reentrant(runtime.clone()))
        .unwrap();
    assert_eq!(
        run_module(&mut context, "import x from 'x.js'; globalThis.x = x;").unwrap(),
        Value::Undefined
    );
    assert_eq!(context.eval("x").unwrap(), Value::Int(1));
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "a collection at every allocation makes filling 8 MiB take minutes"
)]
fn a_heap_cap_surfaces_as_out_of_memory() {
    let runtime = Runtime::with_options(RuntimeOptions {
        heap: HeapLimits { max_bytes: 8 << 20 },
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    assert_eq!(
        context.eval("var keep = []; for (;;) keep.push({ a: keep.length });"),
        Err(RuntimeError::OutOfMemory)
    );
}

/// A compile that runs out of heap while it lowers the code fails with the
/// cap's `OutOfMemory`, as one that runs out while it parses does, not as an
/// internal error: an embedder that frees memory and tries again tells them
/// apart by it.
#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "a collection at every allocation makes filling 8 MiB take minutes"
)]
fn a_compile_past_the_heap_cap_is_out_of_memory() {
    let runtime = Runtime::with_options(RuntimeOptions {
        heap: HeapLimits { max_bytes: 8 << 20 },
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    assert_eq!(
        context.eval("var keep = []; for (;;) keep.push({ a: keep.length });"),
        Err(RuntimeError::OutOfMemory)
    );
    // The fill stops at the first arena growth past the cap, which can leave
    // a few MiB of the 8 free (2.4 MiB once the builtin natives' `length`
    // and `name` were made pending): a compile of this size needs about
    // 4.8 MiB, more than such a remainder.
    let mut source = String::from("(function () { var out = 0;\n");
    for line in 0..16000 {
        source.push_str(&format!("out += {line} * 2 + (out > {line} ? 1 : 0);\n"));
    }
    source.push_str("return out; })");
    let compiled = context.compile_with_options(
        &source,
        &quickjs_oxide::engine::api::core::CompileOptions::new("big.js").transient(),
    );
    assert!(
        matches!(compiled, Err(RuntimeError::OutOfMemory)),
        "{:?}",
        compiled.err()
    );
}

#[test]
fn a_small_heap_runs_js_with_compact_growth_even_at_the_default_gc_budget() {
    use quickjs_oxide::engine::api::core::RuntimeConfig;

    // Shared builtin names let even the default growth steps fit 160 KiB.
    let cap = 128 << 10;
    let mut gc_only = RuntimeConfig::low_memory().with_lazy_builtins(false);
    gc_only.options.heap.max_bytes = cap;
    gc_only.compact_growth = false;
    assert!(matches!(
        Runtime::try_with_config(gc_only),
        Err(RuntimeError::OutOfMemory)
    ));
    for mut config in [RuntimeConfig::default(), RuntimeConfig::low_memory()] {
        config.options.heap.max_bytes = cap;
        config.compact_growth = true;
        let runtime = Runtime::try_with_config(config).unwrap();
        let context = runtime.context();
        let result = context.eval("(() => { const p = {x: 40, y: 2}; return p.x + p.y })()");
        assert_eq!(result.unwrap(), Value::Int(42));
        assert!(runtime.memory_report().unwrap().reserved_bytes() <= cap);
    }
}

#[test]
fn a_small_heap_reports_oom_for_script_constants_and_can_retry() {
    use quickjs_oxide::engine::api::core::RuntimeConfig;
    let mut config = RuntimeConfig::low_memory();
    config.options.heap.max_bytes = 160 << 10;
    let runtime = Runtime::try_with_config(config).unwrap();
    let context = runtime.context();
    // The string alone consumes the cap, independent of the size of the realm.
    let script = format!("'{}'", "x".repeat(config.options.heap.max_bytes));
    assert_eq!(context.eval(&script), Err(RuntimeError::OutOfMemory));
    assert_eq!(
        runtime.disassemble(script.as_bytes(), "test.js"),
        Err(RuntimeError::OutOfMemory)
    );
    assert_eq!(context.eval("40 + 2").unwrap(), Value::Int(42));
}

#[test]
fn a_host_can_handle_an_impossible_heap_at_startup() {
    use quickjs_oxide::engine::api::core::{RuntimeConfig, SystemHost};
    let mut config = RuntimeConfig::default();
    config.options.heap.max_bytes = 1;
    assert!(matches!(
        Runtime::try_with_host_config(SystemHost, config),
        Err(RuntimeError::OutOfMemory)
    ));
}

#[test]
fn memory_report_counts_a_known_graph() {
    let (runtime, context) = runtime();
    runtime.run_gc().unwrap();
    let before = runtime.memory_report().unwrap();
    context
        .eval("var graph = []; for (var i = 0; i < 1000; i++) graph.push({});")
        .unwrap();
    runtime.run_gc().unwrap();
    let after = runtime.memory_report().unwrap();
    assert_eq!(after.objects.live - before.objects.live, 1001);
    context.eval("graph = null").unwrap();
    runtime.run_gc().unwrap();
    let freed = runtime.memory_report().unwrap();
    assert_eq!(freed.objects.live, before.objects.live);
    assert!(freed.reserved_bytes() > 0);
    assert_eq!(freed.cap, usize::MAX);
    assert!(freed.code.units > 0);
    let text = freed.to_string();
    assert!(text.contains("objects"), "{text}");
}

/// The caches of units a collection frees go back: a collection with no
/// script running moves the live dynamic units' caches down and gives back
/// the free end and the room, and a moved unit's caches still serve it.
#[test]
fn a_collection_gives_back_the_caches_of_units_that_went() {
    let (runtime, context) = runtime();
    let report = || runtime.memory_report().unwrap();
    let start = report();
    // 400 run-time units, each with five property caches, and one kept
    // after them.
    context
        .eval(
            "for (let i = 0; i < 400; i++) (0, eval)('(function (o) { return o.a' + i + ' + o.b + o.c + o.d + o.e; })')({}); \
             var keep = (0, eval)('(function (o) { return o.x + o.y; })'); keep({ x: 1, y: 2 });",
        )
        .unwrap();
    let busy = report();
    // A collection at every allocation frees the units as the loop goes.
    let stress = cfg!(feature = "gc-stress");
    assert!(
        stress || busy.ic_entries >= start.ic_entries + 2000,
        "{} -> {}",
        start.ic_entries,
        busy.ic_entries
    );
    runtime.run_gc().unwrap();
    let after = report();
    assert!(
        after.ic_entries < start.ic_entries + 200,
        "entries {} -> {} -> {}, free {}",
        start.ic_entries,
        busy.ic_entries,
        after.ic_entries,
        after.ic_free
    );
    assert!(
        stress || after.table_bytes + 16 * 1000 < busy.table_bytes,
        "table bytes {} -> {}",
        busy.table_bytes,
        after.table_bytes
    );
    for _ in 0..3 {
        assert_eq!(context.eval("keep({ x: 3, y: 4 })").unwrap(), Value::Int(7));
    }
    assert_eq!(context.eval("keep({ y: 1, x: 5 })").unwrap(), Value::Int(6));
}

/// The shared-atoms probe classes every live atom once: a fresh runtime's
/// are its builtins'; code and a host's keys add theirs.
#[test]
fn the_atom_census_classes_each_atom_once() {
    let (runtime, context) = runtime();
    let fresh = runtime.atom_census().unwrap();
    assert_eq!(fresh.total, fresh.builtin);
    // The builtins' names are the process's shared atoms.
    assert_eq!(fresh.shared, fresh.total);
    context
        .eval(
            "var census = (0, eval)('(function (o) { return o.censusKey + o.length; })'); \
             var made = JSON.parse('{\"hostKey1\": 1, \"hostKey2\": 2}'); census(made);",
        )
        .unwrap();
    let busy = runtime.atom_census().unwrap();
    assert_eq!(
        busy.total,
        busy.builtin
            + busy.image_code
            + busy.static_code
            + busy.dynamic_code
            + busy.constants
            + busy.object_keys
            + busy.other,
        "{busy}"
    );
    assert!(busy.static_code >= 2, "census, made: {busy}");
    assert!(busy.dynamic_code >= 1, "censusKey: {busy}");
    assert!(busy.object_keys >= 2, "hostKey1, hostKey2: {busy}");
}

/// Keys made from run-time data (a parsed map's keys, a host's map keys)
/// are the runtime's own atoms and never enter the process's shared table;
/// keys the embedder declares are shared.
#[test]
fn runtime_map_keys_stay_out_of_the_shared_table() {
    let (runtime, context) = runtime();
    let before = runtime.atom_census().unwrap();
    // Declared: shared, in this runtime and for the process.
    assert_eq!(
        runtime
            .share_keys(["declaredKeyAlpha", "declaredKeyBeta", "12"])
            .unwrap(),
        2
    );
    let declared = runtime.atom_census().unwrap();
    assert_eq!(declared.shared, before.shared + 2);
    // A parsed map's keys, a host's map keys, a computed key.
    context
        .eval(
            "var parsed = JSON.parse('{\"mapKeyFromJson7f3a\": 1, \"mapKeyFromJson9c1d\": 2}'); \
             var computed = {}; computed['mapKeyComputed' + 41] = 1;",
        )
        .unwrap();
    let object = context.new_object().unwrap();
    for name in ["hostMapKey5e2b", "hostMapKey8d4f"] {
        let key = runtime.intern_property_key(name).unwrap();
        context.set_property(&object, &key, Value::Int(1)).unwrap();
    }
    let global = context.global_object().unwrap();
    let held = runtime.intern_property_key("hostMapHolder").unwrap();
    context
        .set_property(&global, &held, Value::Object(object))
        .unwrap();
    // Keys a declared-key scope did not cover stay the runtime's own, and
    // the declared ones are found again as shared.
    let after = runtime.atom_census().unwrap();
    assert_eq!(after.shared, declared.shared, "{after}");
    assert!(after.total >= declared.total + 6, "{after}");
    assert_eq!(
        runtime.share_keys(["declaredKeyAlpha"]).unwrap(),
        1,
        "a declared key stays shared"
    );
    // A scope that shares every new atom: the embedder's start.
    let scoped = runtime
        .sharing_atoms(|| {
            runtime
                .intern_property_key("startScopedKey3a9e")
                .and_then(|key| context.set_property(&global, &key, Value::Int(3)))
        })
        .unwrap();
    assert!(scoped.is_ok());
    assert_eq!(runtime.atom_census().unwrap().shared, after.shared + 1);
}

/// A frozen `RegExp.prototype` whose methods and flag getters are still
/// the intrinsics keeps the pristine replace (the sandbox's lockdown); a
/// replaced `exec`, a replaced flag getter or a flag made a data property
/// holding the getter takes the generic path, which observes them.
#[test]
fn a_frozen_regexp_prototype_stays_pristine_until_a_method_changes() {
    let calls = |runtime: &Runtime| runtime.regexp_pristine_calls().unwrap().unwrap();
    let text = |context: &Context, source: &str| match context.eval(source) {
        Ok(Value::String(text)) => text.to_utf8_lossy(),
        Ok(Value::Bool(flag)) => flag.to_string(),
        other => format!("{other:?}"),
    };
    let escape =
        "'a<b>&c'.replace(/[&<>]/g, (c) => c === '&' ? '&amp;' : c === '<' ? '&lt;' : '&gt;')";

    let (runtime, context) = self::runtime();
    let before = calls(&runtime);
    assert_eq!(text(&context, escape), "a&lt;b&gt;&amp;c");
    let pristine = calls(&runtime);
    assert!(pristine > before);
    context.eval("Object.freeze(RegExp.prototype)").unwrap();
    assert_eq!(text(&context, escape), "a&lt;b&gt;&amp;c");
    assert!(
        calls(&runtime) > pristine,
        "a frozen prototype is still pristine"
    );

    // `exec` replaced after the shape changed: observed.
    let (runtime, context) = self::runtime();
    context
        .eval(
            "RegExp.prototype.extra = 1; var seen = 0; var exec = RegExp.prototype.exec; \
             RegExp.prototype.exec = function (s) { seen++; return exec.call(this, s); };",
        )
        .unwrap();
    let before = calls(&runtime);
    assert_eq!(text(&context, escape), "a&lt;b&gt;&amp;c");
    assert_eq!(calls(&runtime), before);
    assert_eq!(text(&context, "seen > 0"), "true");

    // A flag getter replaced: observed.
    let (runtime, context) = self::runtime();
    context
        .eval(
            "var reads = 0; var global = Object.getOwnPropertyDescriptor(RegExp.prototype, 'global').get; \
             Object.defineProperty(RegExp.prototype, 'global', { get() { reads++; return global.call(this); } });",
        )
        .unwrap();
    let before = calls(&runtime);
    assert_eq!(text(&context, escape), "a&lt;b&gt;&amp;c");
    assert_eq!(calls(&runtime), before);
    assert_eq!(text(&context, "reads > 0"), "true");

    // A flag made a data property holding its own getter: not pristine.
    let (runtime, context) = self::runtime();
    context
        .eval(
            "var g = Object.getOwnPropertyDescriptor(RegExp.prototype, 'global').get; \
             Object.defineProperty(RegExp.prototype, 'global', { value: g });",
        )
        .unwrap();
    let before = calls(&runtime);
    context.eval(escape).unwrap();
    assert_eq!(calls(&runtime), before);
}

#[test]
fn symbol_rope_description_survives_collection_without_other_string_roots() {
    let (runtime, context) = runtime();
    context.eval("var retainedSymbol = (() => { let a = 'a'.repeat(256); let b = 'b'.repeat(256); return Symbol(a + b); })();").unwrap();
    runtime.run_gc().unwrap();
    // Read before allocating replacement strings in JS: reusing the freed slots
    // for identical contents could hide premature collection of the rope halves.
    let result = context.eval("retainedSymbol.description").unwrap();
    assert_eq!(
        text(&result),
        format!("{}{}", "a".repeat(256), "b".repeat(256))
    );
}

#[test]
fn one_character_strings_agree_on_every_path_and_survive_collection() {
    let (runtime, context) = runtime();
    context
        .eval(
            "var s = 'ab\\u00e9\\u03b1'; var parts = [s.charAt(0), s.at(1), s[2], s[3], \
             String.fromCharCode(98), s.split('')[2], JSON.parse('[\"a\", \"\"]')[0], \
             s.match(/(b)/)[1], s.slice(3), s.substring(1, 2), String(7), '' + 0, \
             JSON.parse('\"\\u00e9\"')];",
        )
        .unwrap();
    runtime.run_gc().unwrap();
    runtime.run_gc().unwrap();
    let result = context
        .eval(
            "[parts.join(','), parts[0] === 'a', parts[1] === parts[4], parts[2] === parts[5], \
             parts[3] === '\\u03b1', s.split('').join('') === s].join(';')",
        )
        .unwrap();
    assert_eq!(
        text(&result),
        "a,b,\u{e9},\u{3b1},b,\u{e9},a,b,\u{3b1},b,7,0,\u{e9};true;true;true;true;true"
    );
}

#[test]
fn execution_turns_and_the_stats_entries() {
    let (runtime, context) = runtime();
    context.eval("Promise.resolve().then(() => {})").unwrap();
    let inside = runtime.with_execution_turn(|| runtime.run_pending_job());
    assert!(matches!(inside, Err(RuntimeError::Invariant(_))));
    assert_eq!(
        runtime.run_pending_job().unwrap(),
        PendingJobOutcome::Executed
    );
    assert!(runtime.gc_report().unwrap().starts_with("gc: "));
    let disassembly = runtime
        .disassemble(b"function f(a) { return a + 1; }", "d.js")
        .unwrap();
    assert!(disassembly.contains("AddI"), "{disassembly}");
    assert_eq!(
        runtime.run_gc().unwrap().collections,
        runtime.gc_stats().unwrap().collections
    );
}

#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "gc-stress collects at every allocation"
)]
fn a_manual_gc_policy_collects_only_when_asked() {
    let (runtime, context) = runtime();
    runtime.set_gc_policy(GcPolicy::Manual).unwrap();
    assert_eq!(runtime.gc_policy().unwrap(), GcPolicy::Manual);
    let before = runtime.gc_stats().unwrap().collections;
    context
        .eval("for (var i = 0; i < 200000; i++) ({ i });")
        .unwrap();
    assert_eq!(runtime.gc_stats().unwrap().collections, before);
    runtime.set_gc_policy(GcPolicy::Automatic).unwrap();
    context
        .eval("for (var i = 0; i < 200000; i++) ({ i });")
        .unwrap();
    assert!(runtime.gc_stats().unwrap().collections > before);
}

// ---- host functions ----

use quickjs_oxide::engine::api::core::{FunctionOptions, Js, JsResult, Scope};

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.to_utf8_lossy(),
        other => panic!("not a string: {other:?}"),
    }
}

fn string(text: &str) -> Value {
    Value::String(JsString::try_from_utf8(text).unwrap())
}

#[test]
fn a_host_function_on_the_global_object_reads_its_call() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "describe", 2, |scope: &mut Scope<'_>| {
            let mut parts = vec![scope.argc().to_string()];
            for value in scope.args() {
                parts.push(scope.type_of(&value)?);
            }
            Ok(string(&parts.join(",")))
        })
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("describe(undefined, null, true, 1, 1.5, 2n, 's', Symbol(), {}, () => 0)")
                .unwrap()
        ),
        "10,undefined,object,boolean,number,number,bigint,string,symbol,object,function"
    );
    // Fewer arguments than `length`, and the property's attributes.
    assert_eq!(text(&context.eval("describe()").unwrap()), "0");
    assert_eq!(
        text(
            &context
                .eval(
                    "var d = Object.getOwnPropertyDescriptor(globalThis, 'describe'); \
                     [d.writable, d.enumerable, d.configurable, describe.name, describe.length].join()"
                )
                .unwrap()
        ),
        "true,false,true,describe,2"
    );
    let _ = runtime;
}

#[test]
fn a_method_reads_its_receiver_and_captured_values() {
    let (_, context) = runtime();
    let counter = context
        .new_function(
            FunctionOptions::new("next").data(vec![Value::Int(0)]),
            |scope: &mut Scope<'_>| {
                let Value::Int(n) = scope.data(0) else {
                    panic!("the captured count");
                };
                scope.set_data(0, Value::Int(n + 1))?;
                let this = scope.this();
                let key = PropertyKeyText::key(scope, "base")?;
                let base = match this {
                    Value::Object(object) => scope.get_property(&object, &key)?,
                    _ => Value::Undefined,
                };
                let base = scope.to_number(&base)?;
                Ok(Value::number(base + f64::from(n + 1)))
            },
        )
        .unwrap();
    let object = context.new_object().unwrap();
    let key = context.runtime().intern_property_key("next").unwrap();
    context
        .set_property(&object, &key, Value::from(counter))
        .unwrap();
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("o").unwrap();
    context
        .set_property(&global, &key, Value::Object(object))
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("o.base = 10; [o.next(), o.next(), o.next()].join()")
                .unwrap()
        ),
        "11,12,13"
    );
}

/// A helper that reads a key through either handle.
struct PropertyKeyText;

impl PropertyKeyText {
    fn key(
        js: &mut impl Js,
        name: &str,
    ) -> JsResult<quickjs_oxide::engine::api::core::PropertyKey> {
        let _ = js.global_object()?;
        Ok(
            quickjs_oxide::engine::api::core::PropertyKey::from_js_string(JsString::try_from_utf8(
                name,
            )?),
        )
    }
}

/// Code generic over where it runs: a `Context` or a host function's
/// `Scope`.
fn make_point(js: &mut impl Js, x: f64) -> JsResult<quickjs_oxide::engine::api::core::ObjectRef> {
    let point = js.new_object()?;
    let key = PropertyKeyText::key(js, "x")?;
    js.set_property(&point, &key, Value::number(x))?;
    Ok(point)
}

#[test]
fn code_generic_over_js_runs_on_both_handles() {
    let (_, mut context) = runtime();
    let point = make_point(&mut context, 1.0).unwrap();
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("p").unwrap();
    context
        .set_property(&global, &key, Value::Object(point))
        .unwrap();
    context
        .define_function(&global, "point", 1, |scope: &mut Scope<'_>| {
            let x = scope.arg(0);
            let x = scope.to_number(&x)?;
            Ok(Value::Object(make_point(scope, x)?))
        })
        .unwrap();
    assert_eq!(context.eval("p.x + point(2).x").unwrap(), Value::Int(3));
}

#[test]
fn errors_cross_the_boundary_with_their_values() {
    let (_, context) = runtime();
    let global = context.global_object().unwrap();
    // A script closure's throw propagates through `?` to the script's catch.
    context
        .define_function(&global, "invoke", 1, |scope: &mut Scope<'_>| {
            let Value::Object(function) = scope.arg(0) else {
                return Err(scope.throw_error(NativeErrorKind::Type, "not a function"));
            };
            let function = scope.as_callable(&function)?.expect("callable");
            scope.call(&function, Value::Undefined, &[])
        })
        .unwrap();
    assert_eq!(
        context
            .eval(
                "var thrown = {}; \
                 try { invoke(function () { throw thrown; }); } catch (e) { e === thrown }"
            )
            .unwrap(),
        Value::Bool(true)
    );
    // An error thrown from Rust, with a stack naming the calling line.
    context
        .define_function(&global, "require_x", 1, |scope: &mut Scope<'_>| {
            Err(scope.throw_error(NativeErrorKind::Type, "x is required"))
        })
        .unwrap();
    let result = context
        .eval_with_filename(
            "\n\ntry { require_x(); } catch (e) { [e instanceof TypeError, e.message, e.stack].join('|') }",
            "caller.js",
        )
        .unwrap();
    let result = text(&result);
    assert!(
        result.starts_with(
            "true|x is required|    at require_x (native)\n    at <eval> (caller.js:3"
        ),
        "{result}"
    );
    // Engine errors become InternalErrors the script can catch.
    context
        .define_function(&global, "broken", 0, |_: &mut Scope<'_>| {
            Err(RuntimeError::Invariant("a broken host"))
        })
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("try { broken() } catch (e) { e.name + ': ' + e.message }")
                .unwrap()
        ),
        "InternalError: invariant violated: a broken host"
    );
}

/// Each level is a host call and a script call nested on the native stack,
/// as deep as a builtin's re-entry: the test declares a stack that holds a
/// thousand of them in a debug build.
#[test]
fn rust_and_javascript_recurse_through_each_other() {
    const STACK: usize = 256 << 20;
    let depth = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            quickjs_oxide::engine::api::declare_thread_stack(STACK);
            let (_, context) = runtime();
            let global = context.global_object().unwrap();
            context
                .define_function(&global, "down", 1, |scope: &mut Scope<'_>| {
                    let n = scope.arg(0);
                    let n = scope.to_number(&n)?;
                    if n == 0.0 {
                        return Ok(Value::Int(0));
                    }
                    let global = scope.global_object()?;
                    let key = PropertyKeyText::key(scope, "viaScript")?;
                    let Value::Object(next) = scope.get_property(&global, &key)? else {
                        panic!("viaScript");
                    };
                    let next = scope.as_callable(&next)?.expect("callable");
                    let depth = scope.call(&next, Value::Undefined, &[Value::number(n - 1.0)])?;
                    let depth = scope.to_number(&depth)?;
                    Ok(Value::number(depth + 1.0))
                })
                .unwrap();
            context
                .eval("function viaScript(n) { return down(n); } down(1000)")
                .unwrap()
                .as_number()
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(depth, Some(1000.0));
}

#[test]
fn values_a_host_function_keeps_outlive_its_call() {
    let (_, context) = runtime();
    let kept: Rc<RefCell<Vec<Value>>> = Rc::default();
    let store = Rc::clone(&kept);
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "keep", 1, move |scope: &mut Scope<'_>| {
            store.borrow_mut().push(scope.arg(0));
            Ok(Value::Undefined)
        })
        .unwrap();
    context
        .eval("keep({ tag: 'a' }); keep('text'); keep([1, 2])")
        .unwrap();
    context.runtime().run_gc().unwrap();
    let kept = kept.borrow();
    let Value::Object(first) = &kept[0] else {
        panic!("an object");
    };
    let key = context.runtime().intern_property_key("tag").unwrap();
    assert_eq!(text(&context.get_property(first, &key).unwrap()), "a");
    assert_eq!(text(&kept[1]), "text");
    assert_eq!(context.runtime().print_value(&kept[2]).unwrap(), "[ 1, 2 ]");
}

#[test]
fn a_runtime_whose_function_captured_a_handle_drops() {
    let watch = Rc::new(());
    {
        let (_, context) = runtime();
        let object = context.new_object().unwrap();
        let watched = Rc::clone(&watch);
        let global = context.global_object().unwrap();
        context
            .define_function(&global, "f", 0, move |_: &mut Scope<'_>| {
                let _ = (&object, &watched);
                Ok(Value::Undefined)
            })
            .unwrap();
        assert_eq!(Rc::strong_count(&watch), 2);
    }
    assert_eq!(Rc::strong_count(&watch), 1, "the runtime leaked");
}

#[test]
fn a_handle_used_after_its_runtime_dropped_is_an_error() {
    let (_, context) = runtime();
    let object = context.new_object().unwrap();
    drop(context);
    let (_, other) = runtime();
    assert_eq!(
        other.get_prototype_of(&object),
        Err(RuntimeError::Invariant("a value of a dropped runtime"))
    );
}

#[test]
fn a_panic_in_a_host_function_poisons_the_runtime() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "boom", 0, |_: &mut Scope<'_>| -> JsResult<Value> {
            panic!("host bug")
        })
        .unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| context.eval("boom()")));
    assert!(outcome.is_err());
    assert_eq!(context.eval("1"), Err(RuntimeError::Poisoned));
    assert_eq!(runtime.run_gc().map(drop), Err(RuntimeError::Poisoned));
    assert_eq!(
        RuntimeError::Poisoned.to_string(),
        "the runtime is poisoned: a host function panicked"
    );
}

#[test]
fn a_host_function_uses_its_scope_not_the_context() {
    let (_, context) = runtime();
    let outer = context.clone();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "nested", 0, move |scope: &mut Scope<'_>| {
            assert_eq!(outer.eval("1"), Err(RuntimeError::Reentered));
            // A module compiles and runs from a host function too.
            let module = scope.compile_module_with_filename(
                "export default 1; globalThis.ran = 1",
                "inner.mjs",
            )?;
            scope.execute_module(&module)?;
            scope.eval("6 * 7")
        })
        .unwrap();
    assert_eq!(context.eval("nested()").unwrap(), Value::Int(42));
}

#[test]
fn a_constructor_sees_new_and_new_target() {
    let (_, context) = runtime();
    let point = context
        .new_function(
            FunctionOptions::new("Point").length(1).constructor(),
            |scope: &mut Scope<'_>| {
                if !scope.is_construct() {
                    return Err(scope.throw_error(NativeErrorKind::Type, "use new"));
                }
                let target = scope.new_target();
                let callee = scope.callee();
                assert_eq!(target, Value::from(callee));
                let x = scope.arg(0);
                Ok(Value::Object(make_point(scope, scope_number(x))?))
            },
        )
        .unwrap();
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("Point").unwrap();
    context
        .set_property(&global, &key, Value::from(point))
        .unwrap();
    assert_eq!(context.eval("new Point(5).x").unwrap(), Value::Int(5));
    assert_eq!(
        text(
            &context
                .eval("try { Point(1) } catch (e) { e.message }")
                .unwrap()
        ),
        "use new"
    );
    let plain = context
        .new_function(FunctionOptions::new("plain"), |_: &mut Scope<'_>| {
            Ok(Value::Undefined)
        })
        .unwrap();
    assert!(matches!(
        context.construct(&plain, &[]),
        Err(RuntimeError::Exception(_))
    ));
}

fn scope_number(value: Value) -> f64 {
    value.as_number().unwrap_or(f64::NAN)
}

#[derive(Debug)]
struct Counter(std::cell::Cell<i32>);

#[test]
fn host_objects_carry_the_embedders_value() {
    let (_, context) = runtime();
    let prototype = context.new_object().unwrap();
    context
        .define_function(&prototype, "bump", 0, |scope: &mut Scope<'_>| {
            let Some(counter) = scope.this_host_data::<Counter>()? else {
                return Err(scope.throw_error(NativeErrorKind::Type, "not a Counter"));
            };
            counter.0.set(counter.0.get() + 1);
            Ok(Value::Int(counter.0.get()))
        })
        .unwrap();
    let counter = context
        .new_host_object(Counter(std::cell::Cell::new(40)), Some(&prototype))
        .unwrap();
    assert!(context.host_data::<String>(&counter).unwrap().is_none());
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key("counter").unwrap();
    context
        .set_property(&global, &key, Value::Object(counter.clone()))
        .unwrap();
    assert_eq!(
        context.eval("counter.bump(); counter.bump()").unwrap(),
        Value::Int(42)
    );
    assert_eq!(
        text(
            &context
                .eval("try { counter.bump.call({}) } catch (e) { e.message }")
                .unwrap()
        ),
        "not a Counter"
    );
    let datum = context.host_data::<Counter>(&counter).unwrap().unwrap();
    assert_eq!(datum.0.get(), 42);
    assert!(context.host_data::<Counter>(&prototype).unwrap().is_none());
    // an argument's datum, read without a handle; anything else, or no argument, is none
    let read = context
        .new_function(FunctionOptions::new("read"), |scope: &mut Scope<'_>| {
            Ok(match scope.arg_host_data::<Counter>(0)? {
                Some(counter) => Value::Int(counter.0.get()),
                None => Value::Null,
            })
        })
        .unwrap();
    let key = context.runtime().intern_property_key("read").unwrap();
    context
        .set_property(&global, &key, Value::Object(read.as_object().clone()))
        .unwrap();
    assert_eq!(context.eval("read(counter)").unwrap(), Value::Int(42));
    assert_eq!(context.eval("read({})").unwrap(), Value::Null);
    assert_eq!(context.eval("read(1)").unwrap(), Value::Null);
    assert_eq!(context.eval("read()").unwrap(), Value::Null);
}

#[test]
fn a_host_object_reads_as_an_ordinary_object() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    let plain = context
        .new_host_object(Counter(std::cell::Cell::new(0)), None)
        .unwrap();
    let key = runtime.intern_property_key("plain").unwrap();
    context
        .set_property(&global, &key, Value::Object(plain.clone()))
        .unwrap();
    context.eval("plain.x = 1").unwrap();
    assert_eq!(
        runtime.print_value(&Value::Object(plain)).unwrap(),
        "Object { x: 1 }"
    );
    assert_eq!(
        text(
            &context
                .eval("typeof plain + ' ' + Object.prototype.toString.call(plain)")
                .unwrap()
        ),
        "object [object Object]"
    );
    let Value::Object(prototype) = context
        .eval("({ [Symbol.toStringTag]: 'Counter' })")
        .unwrap()
    else {
        panic!("an object");
    };
    let tagged = context
        .new_host_object(Counter(std::cell::Cell::new(0)), Some(&prototype))
        .unwrap();
    let key = runtime.intern_property_key("tagged").unwrap();
    context
        .set_property(&global, &key, Value::Object(tagged))
        .unwrap();
    assert_eq!(
        text(&context.eval("String(tagged)").unwrap()),
        "[object Counter]"
    );
}

#[test]
fn a_module_loader_makes_host_functions() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            _: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let function = scope
                .new_function(FunctionOptions::new("seven"), |_: &mut Scope<'_>| {
                    Ok(Value::Int(7))
                })
                .map_err(|_| Value::Undefined)?;
            let holder = scope
                .new_host_object(5_u8, None)
                .map_err(|_| Value::Undefined)?;
            drop(holder);
            let _ = function;
            Ok(ModuleSource::source("export default 1;"))
        }
    }
    let (runtime, context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    let module = context
        .compile_module("import one from 'x'; globalThis.one = one;")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("one").unwrap(), Value::Int(1));
}

// ---- interrupts ----

/// Interrupts `runtime` from another thread after `after`.
fn interrupt_later(runtime: &Runtime, after: std::time::Duration) -> std::thread::JoinHandle<()> {
    let handle = runtime.interrupt_handle();
    std::thread::spawn(move || {
        std::thread::sleep(after);
        handle.interrupt();
    })
}

#[test]
fn a_sampler_counts_the_running_stacks_by_function_and_line() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (runtime, context) = runtime();
    // No samples before the profiler starts.
    assert_eq!(runtime.take_samples().unwrap(), Vec::new());
    let flag = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    runtime.start_sampling(Arc::clone(&flag)).unwrap();
    let ticker = {
        let (flag, done) = (Arc::clone(&flag), Arc::clone(&done));
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                flag.store(true, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        })
    };
    let result = context.eval(
        "function hot(n) {\n  let s = 0;\n  for (let i = 0; i < n; i++) s += i % 7;\n  return s;\n}\n\
         function outer() { return hot(4000000); }\nouter();",
    );
    done.store(true, Ordering::Relaxed);
    ticker.join().unwrap();
    assert!(result.is_ok(), "{result:?}");
    let samples = runtime.take_samples().unwrap();
    let total: u64 = samples.iter().map(|(_, count)| count).sum();
    assert!(total > 0, "{samples:?}");
    // the loop's back-edge is on line 3, and hot was called from outer
    assert!(
        samples
            .iter()
            .any(|(stack, _)| stack.starts_with("hot:3;outer:6")),
        "{samples:?}"
    );
    // A take empties the counts; a stop drops the profiler.
    assert_eq!(runtime.take_samples().unwrap(), Vec::new());
    runtime.stop_sampling().unwrap();
    flag.store(true, Ordering::Relaxed);
    context.eval("hot(100000)").unwrap();
    assert_eq!(runtime.take_samples().unwrap(), Vec::new());
}

#[test]
fn a_sample_asked_while_a_host_function_runs_is_its_own() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (runtime, context) = runtime();
    let flag = Arc::new(AtomicBool::new(false));
    runtime.start_sampling(Arc::clone(&flag)).unwrap();
    let global = context.global_object().unwrap();
    let asked = Arc::clone(&flag);
    context
        .define_function(&global, "slow", 0, move |_scope: &mut Scope<'_>| {
            // the timer's tick lands while the host function runs
            asked.store(true, Ordering::Relaxed);
            Ok(Value::Undefined)
        })
        .unwrap();
    context
        .eval("function caller() {\n  for (let i = 0; i < 50; i++) slow();\n}\ncaller();")
        .unwrap();
    let samples = runtime.take_samples().unwrap();
    assert!(
        samples
            .iter()
            .any(|(stack, _)| stack.starts_with("slow (native);caller:2")),
        "{samples:?}"
    );
}

#[test]
fn a_thread_interrupts_an_endless_loop_while_a_sampler_runs() {
    let (runtime, context) = runtime();
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    runtime.start_sampling(flag).unwrap();
    let started = std::time::Instant::now();
    let thread = interrupt_later(&runtime, std::time::Duration::from_millis(50));
    assert_eq!(
        context.eval("while (true) {}"),
        Err(RuntimeError::Interrupted)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    thread.join().unwrap();
    runtime.interrupt_handle().clear();
}

#[test]
fn a_thread_interrupts_an_endless_loop() {
    let (runtime, context) = runtime();
    let started = std::time::Instant::now();
    let thread = interrupt_later(&runtime, std::time::Duration::from_millis(50));
    assert_eq!(
        context.eval("while (true) {}"),
        Err(RuntimeError::Interrupted)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    thread.join().unwrap();
    // The flag stays set until cleared.
    assert_eq!(context.eval("for (;;) {}"), Err(RuntimeError::Interrupted));
    runtime.interrupt_handle().clear();
    assert_eq!(context.eval("1 + 1").unwrap(), Value::Int(2));
}

#[test]
fn neither_catch_nor_finally_runs_for_an_interrupt() {
    let (runtime, context) = runtime();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("try { while (true) {} } catch (e) { globalThis.caught = true }"),
        Err(RuntimeError::Interrupted)
    );
    assert_eq!(
        context.eval("try { do {} while (true) } finally { globalThis.ran = true }"),
        Err(RuntimeError::Interrupted)
    );
    // An async function's body is not turned into a rejection.
    assert_eq!(
        context.eval("var q = (async () => { while (true) {} })()"),
        Err(RuntimeError::Interrupted)
    );
    // A recursion without loops is interrupted at its calls.
    assert_eq!(
        context.eval("function f() { f(); } try { f() } catch (e) { globalThis.caught = true }"),
        Err(RuntimeError::Interrupted)
    );
    runtime.interrupt_handle().clear();
    assert_eq!(
        context
            .eval("[typeof caught, typeof ran, typeof q].join()")
            .unwrap(),
        string("undefined,undefined,undefined")
    );
    assert!(!runtime.is_job_pending().unwrap());
}

#[test]
fn an_interrupted_executor_leaves_no_rejected_promise() {
    let (runtime, context) = runtime();
    runtime.set_track_rejections(true).unwrap();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("var p = new Promise(() => { while (true) {} })"),
        Err(RuntimeError::Interrupted)
    );
    runtime.interrupt_handle().clear();
    assert!(!runtime.is_job_pending().unwrap());
    assert!(runtime.take_unhandled_rejections().unwrap().is_empty());
    assert_eq!(context.eval("typeof p").unwrap(), string("undefined"));
}

#[test]
fn an_interrupted_job_leaves_the_next_runnable() {
    let (runtime, context) = runtime();
    context
        .eval(
            "Promise.resolve().then(() => { while (true) {} }); \
             Promise.resolve().then(() => { globalThis.second = 2 });",
        )
        .unwrap();
    runtime.interrupt_handle().interrupt();
    assert_eq!(runtime.run_jobs(), Err(RuntimeError::Interrupted));
    runtime.interrupt_handle().clear();
    assert!(runtime.is_job_pending().unwrap());
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("second").unwrap(), Value::Int(2));
}

#[test]
fn a_host_hook_sets_a_deadline() {
    struct Deadline(std::time::Instant);
    impl Host for Deadline {
        fn interrupt(&mut self) -> bool {
            std::time::Instant::now() >= self.0
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
    let runtime = Runtime::with_host(Deadline(deadline), RuntimeOptions::default());
    let context = runtime.context();
    assert_eq!(
        context.eval("var n = 0; while (true) { n++; }"),
        Err(RuntimeError::Interrupted)
    );
    assert!(std::time::Instant::now() >= deadline);
}

/// A host's limit on the steps of one match throws an error the script can
/// catch, and the runtime goes on; a match within it, a loop of many matches
/// that together pass it, and a runtime without a limit are left alone.
#[test]
fn a_host_limits_the_steps_of_one_regexp_match() {
    struct Limited(Option<u64>);
    impl Host for Limited {
        fn regexp_step_limit(&mut self) -> Option<u64> {
            self.0
        }
    }
    let run = |limit: Option<u64>, source: &str| {
        let runtime = Runtime::with_host(Limited(limit), RuntimeOptions::default());
        runtime.context().eval(source)
    };
    let limit = Some(1_000_000);
    // a one-byte and a two-byte subject, and through replace
    for source in [
        "/(a+)+$/.test('a'.repeat(40) + '!')",
        "/(a+)+$/.test('a'.repeat(40) + '\\u{20ac}')",
        "('a'.repeat(40) + '!').replace(/(a+)+$/, '')",
    ] {
        let caught = format!(
            "var name = 'none'; try {{ {source} }} catch (e) {{ name = e.name + ': ' + e.message }} name"
        );
        assert_eq!(
            run(limit, &caught),
            Ok(string(
                "InternalError: regular expression takes too many steps"
            )),
            "{source}"
        );
    }
    // each match is short, all of them take some 4 million steps
    let many = "'ab '.repeat(200000).match(/a[a-z]*b/g).length";
    assert_eq!(run(limit, many), Ok(Value::Int(200_000)));
    // about 6 million steps in one match: over the limit, and within none
    let long = "/(a+)+$/.test('a'.repeat(20) + '!')";
    assert!(run(limit, long).is_err());
    assert_eq!(run(None, long), Ok(Value::Bool(false)));
}

#[test]
fn a_backtracking_regexp_stops_at_an_interrupt() {
    // (a+)+$ on a long run of a's that does not end the input backtracks
    // exponentially: only the matcher's own polling stops it.
    struct Deadline(std::time::Instant);
    impl Host for Deadline {
        fn interrupt(&mut self) -> bool {
            std::time::Instant::now() >= self.0
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
    let timed = Runtime::with_host(Deadline(deadline), RuntimeOptions::default());
    let timed_context = timed.context();
    let started = std::time::Instant::now();
    assert_eq!(
        timed_context.eval(
            "try { /(a+)+$/.test('a'.repeat(40) + '!') } catch (e) { globalThis.caught = 1 }"
        ),
        Err(RuntimeError::Interrupted)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    // Uncatchable, as the loop's interrupt is.
    assert_eq!(
        timed_context.eval("typeof caught").unwrap(),
        string("undefined")
    );
    // A two-byte subject, through replace, and from another thread.
    let (runtime, context) = self::runtime();
    let thread = interrupt_later(&runtime, std::time::Duration::from_millis(50));
    assert_eq!(
        context.eval("('ж' + 'a'.repeat(40) + '!').replace(/(a+)+$/, () => 'x')"),
        Err(RuntimeError::Interrupted)
    );
    thread.join().unwrap();
    runtime.interrupt_handle().clear();
    assert_eq!(
        context.eval("/(a+)+$/.test('aaa')").unwrap(),
        Value::Bool(true)
    );
}

#[test]
fn a_counted_regexp_loop_stops_at_an_interrupt() {
    // No backtracking: counted loops of empty bodies, alone and before a
    // failing character at every start position. The bodies are `\b|`: an
    // empty body is elided at compile time and an absent literal rejects the
    // search before any loop runs.
    struct Deadline(std::time::Instant);
    impl Host for Deadline {
        fn interrupt(&mut self) -> bool {
            std::time::Instant::now() >= self.0
        }
    }
    for source in [
        "/(?:(?:\\b|){2147483646}){2147483646}y/.test('y')",
        "/(?:\\b|){2147483646}y/.test('a'.repeat(1000) + 'y')",
        // Each attempt fails forward, 20,000 characters in, at every start.
        "new RegExp('a'.repeat(20000) + 'b').test('a'.repeat(1 << 22))",
        // A /g loop of matches, each inside its search's first chunk.
        "('a'.repeat(24000) + 'b').repeat(1000).match(new RegExp('a'.repeat(20000) + 'b', 'g'))",
        "('a'.repeat(24000) + 'b').repeat(1000).replace(new RegExp('a'.repeat(20000) + 'b', 'g'), () => 'x')",
    ] {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
        let runtime = Runtime::with_host(Deadline(deadline), RuntimeOptions::default());
        let context = runtime.context();
        let started = std::time::Instant::now();
        assert_eq!(
            context.eval(source),
            Err(RuntimeError::Interrupted),
            "{source}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{source}"
        );
    }
}

#[test]
fn an_interrupt_unwinds_through_a_host_function() {
    let (runtime, context) = runtime();
    let global = context.global_object().unwrap();
    let seen = Rc::new(RefCell::new(None));
    let record = Rc::clone(&seen);
    context
        .define_function(&global, "spin", 1, move |scope: &mut Scope<'_>| {
            let Value::Object(function) = scope.arg(0) else {
                panic!("a function");
            };
            let function = scope.as_callable(&function)?.expect("callable");
            let result = scope.call(&function, Value::Undefined, &[]);
            *record.borrow_mut() = Some(result.clone());
            result
        })
        .unwrap();
    runtime.interrupt_handle().interrupt();
    assert_eq!(
        context.eval("try { spin(() => { while (true) {} }) } catch (e) { globalThis.caught = 1 }"),
        Err(RuntimeError::Interrupted)
    );
    assert_eq!(*seen.borrow(), Some(Err(RuntimeError::Interrupted)));
    runtime.interrupt_handle().clear();
    assert_eq!(context.eval("typeof caught").unwrap(), string("undefined"));
}

#[test]
fn only_back_edges_poll() {
    let (runtime, _) = runtime();
    let text = runtime
        .disassemble(
            b"var i = 0; while (i < 3) { if (i) break; i++; }",
            "loop.js",
        )
        .unwrap();
    let jumps: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|op| op.starts_with("Jmp"))
        .collect();
    // The `break` jumps forward; the loop's end jumps back.
    assert_eq!(jumps, ["Jmp", "JmpBack"], "{text}");
}

// ---- promises from Rust ----

use quickjs_oxide::engine::api::core::PromiseCapability;

#[test]
fn a_host_function_returns_a_promise_the_embedder_settles() {
    let (runtime, context) = runtime();
    let pending: Rc<RefCell<Vec<PromiseCapability>>> = Rc::default();
    let keep = Rc::clone(&pending);
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "later", 0, move |scope: &mut Scope<'_>| {
            let capability = scope.new_promise()?;
            let promise = capability.promise.clone();
            keep.borrow_mut().push(capability);
            Ok(Value::Object(promise))
        })
        .unwrap();
    context
        .eval(
            "(async () => { globalThis.got = await later(); })(); \
             later().catch(e => { globalThis.caught = e; }); \
             later().then(v => { globalThis.followed = v; });",
        )
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("typeof got").unwrap(), string("undefined"));
    let mut context = context;
    let capabilities = pending.borrow().clone();
    assert_eq!(
        runtime
            .promise_snapshot(&capabilities[0].promise)
            .unwrap()
            .unwrap()
            .state(),
        PromiseState::Pending
    );
    capabilities[0]
        .resolve(&mut context, Value::Int(5))
        .unwrap();
    // Settling twice is a no-op.
    capabilities[0]
        .resolve(&mut context, Value::Int(6))
        .unwrap();
    capabilities[1].reject(&mut context, string("no")).unwrap();
    let thenable = context
        .eval("({ then(resolve) { resolve('via then'); } })")
        .unwrap();
    capabilities[2].resolve(&mut context, thenable).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("got").unwrap(), Value::Int(5));
    assert_eq!(context.eval("caught").unwrap(), string("no"));
    assert_eq!(context.eval("followed").unwrap(), string("via then"));
    let fulfilled = runtime
        .promise_snapshot(&capabilities[0].promise)
        .unwrap()
        .unwrap();
    assert_eq!(fulfilled.state(), PromiseState::Fulfilled);
    assert_eq!(fulfilled.result(), &Value::Int(5));
    assert_eq!(
        runtime
            .promise_snapshot(&capabilities[1].promise)
            .unwrap()
            .unwrap()
            .state(),
        PromiseState::Rejected
    );
}

#[test]
fn promise_then_runs_host_handlers() {
    let (runtime, context) = runtime();
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let (on_value, on_error) = (Rc::clone(&seen), Rc::clone(&seen));
    let Value::Object(resolved) = context.eval("Promise.resolve(42)").unwrap() else {
        panic!("a promise");
    };
    let chained = context
        .promise_then(
            &resolved,
            move |scope: &mut Scope<'_>| {
                let value = scope.arg(0);
                on_value.borrow_mut().push(format!("value {value:?}"));
                Ok(Value::Int(1))
            },
            move |scope: &mut Scope<'_>| {
                let reason = scope.arg(0);
                on_error.borrow_mut().push(format!("reason {reason:?}"));
                Ok(Value::Undefined)
            },
        )
        .unwrap();
    let Value::Object(rejected) = context.eval("Promise.reject('bad')").unwrap() else {
        panic!("a promise");
    };
    let record = Rc::clone(&seen);
    context
        .promise_then(
            &rejected,
            |_: &mut Scope<'_>| Ok(Value::Undefined),
            move |scope: &mut Scope<'_>| {
                let reason = scope.arg(0);
                record.borrow_mut().push(format!("reason {reason:?}"));
                Ok(Value::Undefined)
            },
        )
        .unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(*seen.borrow(), ["value Int(42)", "reason String(\"bad\")"]);
    let chained = runtime.promise_snapshot(&chained).unwrap().unwrap();
    assert_eq!(chained.result(), &Value::Int(1));
}

#[test]
fn an_unsettled_capability_leaks_nothing() {
    let (runtime, context) = runtime();
    let capability = context.new_promise().unwrap();
    assert_eq!(
        runtime
            .promise_snapshot(&capability.promise)
            .unwrap()
            .unwrap()
            .state(),
        PromiseState::Pending
    );
    runtime.run_gc().unwrap();
    let before = runtime.memory_report().unwrap().objects.live;
    for _ in 0..100 {
        drop(context.new_promise().unwrap());
    }
    runtime.run_gc().unwrap();
    assert_eq!(runtime.memory_report().unwrap().objects.live, before);
}

// ---- native modules ----

#[test]
fn a_defined_module_is_imported_by_name() {
    let (runtime, context) = runtime();
    let add = context
        .new_function(
            FunctionOptions::new("add").length(2),
            |scope: &mut Scope<'_>| {
                let (a, b) = (scope.arg(0), scope.arg(1));
                Ok(Value::number(scope.to_number(&a)? + scope.to_number(&b)?))
            },
        )
        .unwrap();
    context
        .define_module(
            "host:math",
            vec![
                ("add".into(), Value::from(add)),
                ("pi".into(), Value::Float(3.5)),
                ("default".into(), string("the default")),
            ],
        )
        .unwrap();
    let module = context
        .compile_module(
            "import { add, pi } from 'host:math'; import d from 'host:math'; \
             import * as m from 'host:math'; \
             globalThis.result = [add(2, 3), pi, d, Object.keys(m).join()].join('|');",
        )
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(
        context.eval("result").unwrap(),
        string("5|3.5|the default|add,default,pi")
    );
    // A missing name is the usual link-time SyntaxError.
    let module = context
        .compile_module("import { nope } from 'host:math';")
        .unwrap();
    let thrown = match context.execute_module(&module) {
        Err(RuntimeError::Exception(error)) => runtime.print_value(&error).unwrap(),
        Ok(Value::Object(promise)) => {
            runtime.run_jobs().unwrap();
            let snapshot = runtime.promise_snapshot(&promise).unwrap().unwrap();
            runtime.print_value(snapshot.result()).unwrap()
        }
        other => panic!("{other:?}"),
    };
    assert!(thrown.starts_with("SyntaxError"), "{thrown}");
}

#[test]
fn a_loader_returns_a_synthetic_module() {
    struct Loader;
    impl ModuleLoader for Loader {
        fn load(
            &mut self,
            scope: &mut ModuleScope<'_>,
            name: &str,
            _: &ModuleImportAttributes,
        ) -> Result<ModuleSource, Value> {
            let name_value = Value::String(JsString::try_from_utf8(name).unwrap());
            let seven = scope
                .new_function(FunctionOptions::new("seven"), |_: &mut Scope<'_>| {
                    Ok(Value::Int(7))
                })
                .map_err(|_| Value::Undefined)?;
            Ok(ModuleSource::Synthetic {
                exports: vec![
                    ("name".into(), name_value),
                    ("seven".into(), Value::from(seven)),
                ],
            })
        }
    }
    let (runtime, context) = runtime();
    runtime.set_module_loader(Loader).unwrap();
    let module = context
        .compile_module("import { name, seven } from 'native:x'; globalThis.r = name + seven();")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    assert_eq!(context.eval("r").unwrap(), string("native:x7"));
    // Its namespace prints like a compiled module's.
    let module = context
        .compile_module("import * as ns from 'native:y'; globalThis.ns = ns;")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    context
        .compile_module_with_filename(
            "export const name = 'native:y'; export function seven() { return 7; }",
            "compiled:y",
        )
        .unwrap();
    let module = context
        .compile_module("import * as ns from 'compiled:y'; globalThis.compiled = ns;")
        .unwrap();
    context.execute_module(&module).unwrap();
    runtime.run_jobs().unwrap();
    let ns = context.eval("ns").unwrap();
    let compiled = context.eval("compiled").unwrap();
    assert_eq!(
        runtime.print_value(&ns).unwrap(),
        runtime.print_value(&compiled).unwrap()
    );
    assert_eq!(
        context
            .eval("Object.keys(ns).join() + typeof ns.seven")
            .unwrap(),
        string("name,sevenfunction")
    );
}

// ---- buffers ----

use quickjs_oxide::engine::api::core::TypedArrayKind;

fn global(context: &Context, name: &str, value: Value) {
    let global = context.global_object().unwrap();
    let key = context.runtime().intern_property_key(name).unwrap();
    context.set_property(&global, &key, value).unwrap();
}

#[test]
fn buffer_bytes_round_trip() {
    let (_, context) = runtime();
    let bytes: Vec<u8> = (0..1 << 20).map(|index| (index * 7) as u8).collect();
    let buffer = context.new_array_buffer(&bytes).unwrap();
    assert_eq!(context.array_buffer_len(&buffer).unwrap(), Some(1 << 20));
    assert_eq!(context.array_buffer_to_vec(&buffer).unwrap(), bytes);
    let sum = context
        .with_array_buffer_bytes(&buffer, |bytes| {
            bytes.iter().map(|&b| u64::from(b)).sum::<u64>()
        })
        .unwrap();
    assert_eq!(sum, bytes.iter().map(|&b| u64::from(b)).sum::<u64>());
    // A write is seen by a script's view.
    context.write_array_buffer(&buffer, 3, &[200, 201]).unwrap();
    global(&context, "buffer", Value::Object(buffer.clone()));
    assert_eq!(
        context
            .eval("var u = new Uint8Array(buffer); [u[2], u[3], u[4], u[5]].join()")
            .unwrap(),
        string("14,200,201,35")
    );
    // Offsets at and past the end.
    context.write_array_buffer(&buffer, 1 << 20, &[]).unwrap();
    let past = context.write_array_buffer(&buffer, (1 << 20) - 1, &[1, 2]);
    assert!(thrown(&context, past).starts_with("RangeError"));
    // Not a buffer.
    let object = context.new_object().unwrap();
    assert_eq!(context.array_buffer_len(&object).unwrap(), None);
    let not = context.array_buffer_to_vec(&object);
    assert!(thrown(&context, not).starts_with("TypeError"));
}

#[test]
fn a_detached_buffer_throws_quickjs_s_type_error() {
    let (_, context) = runtime();
    let buffer = context.new_array_buffer(&[1, 2, 3]).unwrap();
    context
        .detach_array_buffer(&Value::Object(buffer.clone()))
        .unwrap();
    assert_eq!(context.array_buffer_len(&buffer).unwrap(), None);
    let read = context.array_buffer_to_vec(&buffer);
    assert!(thrown(&context, read).starts_with("TypeError: ArrayBuffer is detached"),);
    let write = context.write_array_buffer(&buffer, 0, &[1]);
    assert!(thrown(&context, write).starts_with("TypeError: ArrayBuffer is detached"));
}

#[test]
fn typed_array_views_report_their_window() {
    let (_, context) = runtime();
    let Value::Object(array) = context
        .eval("new Float64Array(new ArrayBuffer(64), 16, 3)")
        .unwrap()
    else {
        panic!("a typed array");
    };
    let view = context.typed_array_view(&array).unwrap().unwrap();
    assert_eq!(view.kind, TypedArrayKind::Float64);
    assert_eq!((view.byte_offset, view.length), (16, Some(3)));
    assert_eq!(context.array_buffer_len(&view.buffer).unwrap(), Some(64));
    // A length-tracking view on a resizable buffer follows it.
    let Value::Object(tracking) = context
        .eval("var rb = new ArrayBuffer(8, { maxByteLength: 32 }); new Uint16Array(rb, 2)")
        .unwrap()
    else {
        panic!("a typed array");
    };
    assert_eq!(
        context.typed_array_view(&tracking).unwrap().unwrap().length,
        Some(3)
    );
    context.eval("rb.resize(32)").unwrap();
    assert_eq!(
        context.typed_array_view(&tracking).unwrap().unwrap().length,
        Some(15)
    );
    context.eval("rb.resize(1)").unwrap();
    assert_eq!(
        context.typed_array_view(&tracking).unwrap().unwrap().length,
        None
    );
    // A DataView is not a typed array.
    let Value::Object(data_view) = context.eval("new DataView(new ArrayBuffer(4))").unwrap() else {
        panic!("a DataView");
    };
    assert!(context.typed_array_view(&data_view).unwrap().is_none());
    // Made from Rust.
    let buffer = context.new_array_buffer(&[1, 0, 2, 0, 3, 0]).unwrap();
    let made = context
        .new_typed_array(TypedArrayKind::Uint16, &buffer, 2, Some(2))
        .unwrap();
    global(&context, "made", Value::Object(made));
    assert_eq!(context.eval("[...made].join()").unwrap(), string("2,3"));
}

#[test]
fn a_shared_buffer_round_trips() {
    let (_, context) = runtime();
    let Value::Object(shared) = context
        .eval("var s = new SharedArrayBuffer(4); new Uint8Array(s).set([9, 8, 7, 6]); s")
        .unwrap()
    else {
        panic!("a SharedArrayBuffer");
    };
    assert_eq!(context.array_buffer_to_vec(&shared).unwrap(), [9, 8, 7, 6]);
    context.write_array_buffer(&shared, 1, &[1]).unwrap();
    assert_eq!(
        context
            .with_array_buffer_bytes(&shared, <[u8]>::to_vec)
            .unwrap(),
        [9, 1, 7, 6]
    );
    assert_eq!(context.eval("new Uint8Array(s)[1]").unwrap(), Value::Int(1));
}

mod static_buffer {
    use super::*;
    use quickjs_oxide::engine::api::core::RuntimeConfig;

    static ASSET: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8];

    fn expose(ctx: &Context, buffer: &ObjectRef) {
        global(ctx, "asset", Value::Object(buffer.clone()));
    }

    fn borrows(ctx: &Context, buffer: &ObjectRef, bytes: &'static [u8]) -> bool {
        ctx.with_array_buffer_bytes(buffer, |actual| std::ptr::eq(actual, bytes))
            .unwrap()
    }

    #[test]
    fn writes_through_every_view_match_an_owned_buffer() {
        let rt = Runtime::new();
        let ctx = rt.context();
        for operation in [
            "u[1] = 255",
            "Reflect.defineProperty(u,'2',{value:221})",
            "u.set(new Uint8Array([42,43]), 1)",
            "u.set(u.subarray(1,5), 2)",
            "u.set(new Uint16Array(asset, 0, 3), 1)",
            "u.copyWithin(2,0,5)",
            "u.fill(42,2,4)",
            "u.reverse()",
            "u.sort((a,b) => b-a)",
            "u.subarray(2).setFromHex('face')",
            "u.setFromBase64('AQIDAA==')",
            "new DataView(asset,1).setUint32(1,0xabcdef01,true)",
            "new BigUint64Array(asset)[0] = 0xdeadbeefn",
            "Atomics.store(u, 3, 254)",
            "Atomics.add(u, 2, 4)",
            "Atomics.compareExchange(u, 1, 2, 42)",
            "u[1] = {valueOf(){u[0]=66; return 77}}",
            "try { u.setFromHex('abxx') } catch (e) { if (!(e instanceof SyntaxError)) throw e }",
        ] {
            let script = format!(
                "(() => {{ const u=new Uint8Array(asset), d=new DataView(asset);
                    {operation}; return [u.join(','),d.getUint32(0),d.getUint32(4)].join('|') }})()"
            );
            let owned = ctx.new_array_buffer(ASSET).unwrap();
            expose(&ctx, &owned);
            let expected = ctx.eval(&script).unwrap();
            let borrowed = ctx.new_static_array_buffer(ASSET).unwrap();
            expose(&ctx, &borrowed);
            assert!(borrows(&ctx, &borrowed, ASSET));
            assert_eq!(ctx.eval(&script).unwrap(), expected, "{operation}");
            rt.run_gc().unwrap();
            assert_eq!(
                ctx.array_buffer_to_vec(&borrowed).unwrap(),
                ctx.array_buffer_to_vec(&owned).unwrap(),
                "{operation}"
            );
            assert!(!borrows(&ctx, &borrowed, ASSET), "{operation}");
        }
    }

    #[test]
    fn reads_no_ops_and_failed_conversions_leave_the_asset_in_place() {
        let ctx = Runtime::new().context();
        let b = ctx.new_static_array_buffer(ASSET).unwrap();
        expose(&ctx, &b);
        ctx.write_array_buffer(&b, ASSET.len(), &[]).unwrap();
        assert!(matches!(
            ctx.write_array_buffer(&b, usize::MAX, &[9]),
            Err(RuntimeError::Exception(_))
        ));
        let script = r#"
        (() => {
            const u = new Uint8Array(asset), d = new DataView(asset);
            if (asset.resizable || asset.detached || asset.maxByteLength !== 8) return false;
            if (u[0] !== 1 || d.getUint16(0) !== 258 || Atomics.load(u,2) !== 3) return false;
            if (Atomics.compareExchange(u, 0, 9, 5) !== 1) return false;
            u.fill(9,1,1); u.copyWithin(3,4,4); u.subarray(7).reverse();
            u.set(new Uint8Array(0)); u.setFromHex('');
            let calls = 0;
            u[8] = {valueOf(){ calls++; return 42 }};
            try { u[1] = {valueOf(){ calls++; throw 7 }} } catch(e) { if(e!==7) throw e }
            try { d.setInt32(6,1); return false } catch(e) { if (!(e instanceof RangeError)) throw e }
            try { asset.resize(4); return false } catch(e) { if (!(e instanceof TypeError)) throw e }
            return calls === 2;
        })()
    "#;
        assert_eq!(ctx.eval(script).unwrap(), Value::Bool(true));
        assert!(borrows(&ctx, &b, ASSET));
        ctx.detach_array_buffer(&Value::Object(b.clone())).unwrap();
        assert_eq!(ctx.array_buffer_len(&b).unwrap(), None);
        assert!(ctx.write_array_buffer(&b, 0, &[]).is_err());
        let empty = ctx.new_static_array_buffer(&[]).unwrap();
        ctx.write_array_buffer(&empty, 0, &[]).unwrap();
        assert_eq!(ctx.array_buffer_len(&empty).unwrap(), Some(0));
    }

    #[test]
    fn slicing_and_transfer_keep_independent_backing_and_view_identity() {
        let ctx = Runtime::new().context();
        let b = ctx.new_static_array_buffer(ASSET).unwrap();
        expose(&ctx, &b);
        let Value::Object(slice) = ctx.eval("asset.slice(2,-1)").unwrap() else {
            panic!("slice")
        };
        assert!(borrows(&ctx, &slice, &ASSET[2..7]));
        ctx.write_array_buffer(&slice, 1, &[91]).unwrap();
        assert!(borrows(&ctx, &b, ASSET));
        let Value::Object(moved) = ctx
            .eval("var u=new Uint8Array(asset); asset.transfer(5)")
            .unwrap()
        else {
            panic!("transfer")
        };
        assert!(borrows(&ctx, &moved, &ASSET[..5]));
        assert_eq!(
            ctx.eval("asset.detached && u.length===0").unwrap(),
            Value::Bool(true)
        );
        expose(&ctx, &moved);
        let Value::Object(grown) = ctx.eval("asset.transferToFixedLength(7)").unwrap() else {
            panic!("transferToFixedLength")
        };
        assert_eq!(
            ctx.array_buffer_to_vec(&grown).unwrap(),
            [1, 2, 3, 4, 5, 0, 0]
        );
        assert_eq!(ctx.array_buffer_len(&moved).unwrap(), None);
        assert_eq!(ctx.array_buffer_to_vec(&slice).unwrap(), [3, 91, 5, 6, 7]);
    }

    #[test]
    fn views_hold_the_buffer_across_gc_and_a_first_write_is_local_to_one_runtime() {
        let ctx = Runtime::new().context();
        let other = Runtime::new().context();
        let second = other.new_static_array_buffer(ASSET).unwrap();
        ctx.define_function(
            &ctx.global_object().unwrap(),
            "load",
            0,
            |scope: &mut Scope<'_>| scope.new_static_array_buffer(ASSET).map(Value::Object),
        )
        .unwrap();
        ctx.eval("var u=new Uint8Array(load()), d=new DataView(u.buffer)")
            .unwrap();
        ctx.runtime().run_gc().unwrap();
        let Value::Object(b) = ctx.eval("u.buffer").unwrap() else {
            panic!("buffer")
        };
        assert!(borrows(&ctx, &b, ASSET));
        ctx.write_array_buffer(&b, 0, &[0, 42]).unwrap();
        assert_eq!(ctx.eval("u[1]+d.getUint16(0)").unwrap(), Value::Int(84));
        assert!(borrows(&other, &second, ASSET));
        assert_eq!(other.array_buffer_to_vec(&second).unwrap(), ASSET);
    }

    #[test]
    fn low_memory_rejects_the_copy_before_mutation_and_can_continue() {
        static LARGE: [u8; 512 << 10] = [7; 512 << 10];
        let mut config = RuntimeConfig::low_memory();
        config.options.heap.max_bytes = 256 << 10;
        let rt = Runtime::try_with_config(config).unwrap();
        let ctx = rt.context();
        assert_eq!(ctx.new_array_buffer(&LARGE), Err(RuntimeError::OutOfMemory));
        let b = ctx.new_static_array_buffer(&LARGE).unwrap();
        expose(&ctx, &b);
        assert_eq!(
            ctx.write_array_buffer(&b, 1, &[42]),
            Err(RuntimeError::OutOfMemory)
        );
        ctx.eval("var u=new Uint8Array(asset), d=new DataView(asset)")
            .unwrap();
        for op in [
            "u[0]=0",
            "u.fill(0)",
            "u.set(new Uint8Array([0]))",
            "u.copyWithin(1,0,1)",
            "u.setFromHex('00')",
            "u.reverse()",
            "d.setUint32(0,0)",
            "Atomics.add(u,1,1)",
            "asset.transfer(524289)",
        ] {
            let source = format!(
                "try {{ {op}; false }} catch (e) {{ e instanceof InternalError && e.message==='out of memory' }}"
            );
            assert_eq!(ctx.eval(&source).unwrap(), Value::Bool(true), "{op}");
            assert!(borrows(&ctx, &b, &LARGE), "{op}");
        }
        assert_eq!(
            ctx.eval("u[0] + d.getUint8(1) + 28").unwrap(),
            Value::Int(42)
        );
        assert!(rt.memory_report().unwrap().reserved_bytes() <= config.options.heap.max_bytes);
    }

    #[test]
    fn conversions_can_transfer_or_write_before_the_outer_operation() {
        let ctx = Runtime::new().context();
        for operation in [
            "u[0] = arg",
            "try { d.setInt8(0,arg) } catch(e) { if (!(e instanceof TypeError)) throw e }",
        ] {
            let b = ctx.new_static_array_buffer(ASSET).unwrap();
            expose(&ctx, &b);
            let Value::Object(moved) = ctx
                .eval(&format!(
                    "(() => {{ const u = new Uint8Array(asset), d = new DataView(asset);
                    let moved;
                    const arg = {{ valueOf() {{ moved = asset.transfer(); return 99 }} }};
                    {operation}; return moved }})()"
                ))
                .unwrap()
            else {
                panic!("transferred buffer")
            };
            assert!(borrows(&ctx, &moved, ASSET));
            assert_eq!(ctx.array_buffer_len(&b).unwrap(), None);
        }
        let b = ctx.new_static_array_buffer(ASSET).unwrap();
        expose(&ctx, &b);
        let result = ctx.eval(
            "new Uint8Array(asset.slice({ valueOf() {
                new Uint8Array(asset)[0] = 33; return 0
            } }))[0]",
        );
        assert_eq!(result.unwrap(), Value::Int(33));
    }

    #[test]
    fn resizing_and_transferring_owned_bytes_preserve_the_charge() {
        let mut config = RuntimeConfig::low_memory();
        config.options.heap.max_bytes = 256 << 10;
        let rt = Runtime::try_with_config(config).unwrap();
        let ctx = rt.context();
        ctx.eval("var a = new ArrayBuffer(4, {maxByteLength: 1 << 20})")
            .unwrap();
        let used = || rt.memory_report().unwrap().internals.used_bytes;
        let before = used();
        ctx.eval("a.resize(16384); new Uint8Array(a)[0] = 33")
            .unwrap();
        rt.run_gc().unwrap();
        let grown = used();
        assert_eq!(grown - before, 16384 - 4);
        ctx.eval("a.resize(8)").unwrap();
        assert_eq!(used(), grown);
        for script in ["a.resize(1 << 20)", "a.transfer(1 << 20)"] {
            assert_eq!(ctx.eval(script), Err(RuntimeError::OutOfMemory));
            assert_eq!(
                ctx.eval("a.byteLength === 8 && new Uint8Array(a)[0] === 33")
                    .unwrap(),
                Value::Bool(true)
            );
        }
        ctx.eval("a = a.transferToFixedLength(16384)").unwrap();
        rt.run_gc().unwrap();
        assert_eq!(used(), grown);
        assert_eq!(ctx.eval("new Uint8Array(a)[0]").unwrap(), Value::Int(33));
        ctx.eval("a = null").unwrap();
        rt.run_gc().unwrap();
        assert!(used() < before);
    }

    #[test]
    fn a_growable_shared_buffer_reserves_its_maximum_until_collected() {
        let mut config = RuntimeConfig::low_memory();
        config.options.heap.max_bytes = 256 << 10;
        let rt = Runtime::try_with_config(config).unwrap();
        let ctx = rt.context();
        let used = || rt.memory_report().unwrap().internals.used_bytes;
        let initial = used();
        ctx.eval("var shared = new SharedArrayBuffer(4, {maxByteLength: 65536})")
            .unwrap();
        rt.run_gc().unwrap();
        let reserved = used();
        assert!(reserved >= initial + 65536);
        ctx.eval("shared.grow(65536); Atomics.store(new Uint8Array(shared), 65535, 42)")
            .unwrap();
        rt.run_gc().unwrap();
        assert_eq!(used(), reserved);
        ctx.eval("shared = null").unwrap();
        rt.run_gc().unwrap();
        assert_eq!(used(), initial);
    }

    #[test]
    fn out_of_range_view_indices_do_not_wrap_into_the_asset_on_32_bit_targets() {
        let ctx = Runtime::new().context();
        let b = ctx.new_static_array_buffer(ASSET).unwrap();
        expose(&ctx, &b);
        for operation in [
            "new Uint8Array(asset, 2**32)",
            "new Uint32Array(asset, 0, 2**30)",
            "new DataView(asset, 2**32)",
            "new DataView(asset, 0, 2**32)",
            "new DataView(asset).getUint16(2**32-1)",
            "new DataView(asset).setInt8(2**32, 99)",
            "Atomics.store(new Uint8Array(asset), 2**32, 99)",
        ] {
            let source =
                format!("try {{ {operation}; false }} catch(e) {{ e instanceof RangeError }}");
            assert_eq!(ctx.eval(&source).unwrap(), Value::Bool(true), "{operation}");
        }
        assert!(borrows(&ctx, &b, ASSET));
    }
}

// ---- conversions ----

use quickjs_oxide::engine::api::core::{CallableRef, FromJs, IntoJs, ObjectRef};

#[test]
fn strings_cross_the_boundary_in_every_representation() {
    let (_, context) = runtime();
    let global = context.global_object().unwrap();
    // Each string comes in as a `JsString` and goes back out unchanged.
    context
        .define_function(&global, "echo", 1, |_: &mut Scope<'_>, s: JsString| Ok(s))
        .unwrap();
    context
        .define_function(&global, "lossy", 1, |_: &mut Scope<'_>, s: String| Ok(s))
        .unwrap();
    let cases = [
        ("ASCII", "'plain'", "plain"),
        ("Latin-1", "'caf\\u00e9'", "caf\u{e9}"),
        ("wide", "'\\u4e2d\\u6587'", "\u{4e2d}\u{6587}"),
        ("a pair", "'\\ud83d\\ude00'", "\u{1f600}"),
        ("a lone surrogate", "'a\\ud800b'", "a\u{fffd}b"),
        ("a rope", "'x'.repeat(600) + 'y'.repeat(600)", ""),
        ("empty", "''", ""),
    ];
    for (name, source, utf8) in cases {
        assert_eq!(
            context
                .eval(&format!("var s = {source}; echo(s) === s"))
                .unwrap(),
            Value::Bool(true),
            "{name}"
        );
        if name == "a rope" {
            assert_eq!(
                text(&context.eval("lossy(s)").unwrap()),
                "x".repeat(600) + &"y".repeat(600)
            );
        } else {
            assert_eq!(text(&context.eval("lossy(s)").unwrap()), utf8, "{name}");
        }
    }
    // A string the embedder made, in each representation, read by a script.
    let long = JsString::try_from_utf8(&"x".repeat(600)).unwrap();
    for (string, length) in [
        (long.try_concat(&long).unwrap(), 1200),
        (JsString::from_static("plain"), 5),
        (JsString::try_from_utf8("caf\u{e9}").unwrap(), 4),
        (JsString::try_from_utf16([0x4e2d, 0xd800]).unwrap(), 2),
    ] {
        let key = context.runtime().intern_property_key("given").unwrap();
        context
            .set_property(&global, &key, Value::String(string.clone()))
            .unwrap();
        assert_eq!(context.eval("given.length").unwrap(), Value::Int(length));
        assert_eq!(context.eval("given").unwrap(), Value::String(string));
    }
}

#[test]
fn typed_host_functions_convert_their_arguments_and_result() {
    let (_, context) = runtime();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "add", 2, |_: &mut Scope<'_>, a: f64, b: f64| {
            Ok(a + b)
        })
        .unwrap();
    assert_eq!(context.eval("add(2, '3')").unwrap(), Value::Int(5));
    // A missing argument converts `undefined`.
    assert_eq!(
        context.eval("Number.isNaN(add(1))").unwrap(),
        Value::Bool(true)
    );
    context
        .define_function(
            &global,
            "eight",
            8,
            |_: &mut Scope<'_>,
             a: i32,
             b: u32,
             c: f64,
             d: bool,
             e: String,
             f: Option<i32>,
             g: Vec<i32>,
             h: JsString| {
                Ok(format!(
                    "{a}|{b}|{c}|{d}|{e}|{f:?}|{g:?}|{}",
                    h.to_utf8_lossy()
                ))
            },
        )
        .unwrap();
    assert_eq!(
        text(
            &context
                .eval("eight(-1.9, -1, '2.5', 0, 7, undefined, [1, '2', 3.7], {})")
                .unwrap()
        ),
        "-1|4294967295|2.5|false|7|None|[1, 2, 3]|[object Object]"
    );
    // A conversion that throws is the script's error.
    assert_eq!(
        text(
            &context
                .eval("try { add(Symbol()) } catch (e) { e.message }")
                .unwrap()
        ),
        "cannot convert symbol to number"
    );
    assert_eq!(
        text(
            &context
                .eval("try { eight(0, 0, 0, 0, Symbol()) } catch (e) { e.message }")
                .unwrap()
        ),
        "cannot convert symbol to string"
    );
    assert_eq!(
        text(
            &context
                .eval("try { eight(0, 0, 0, 0, '', 0, 5) } catch (e) { e.name + ': ' + e.message }")
                .unwrap()
        ),
        "TypeError: not an object"
    );
}

#[test]
fn from_js_follows_the_specification_s_conversions() {
    let (_, mut context) = runtime();
    let js = &mut context;
    assert_eq!(i32::from_js(js, Value::Float(f64::NAN)).unwrap(), 0);
    assert_eq!(i32::from_js(js, Value::Float(4294967297.5)).unwrap(), 1);
    assert_eq!(
        i32::from_js(js, Value::Float(2147483648.0)).unwrap(),
        i32::MIN
    );
    assert_eq!(u32::from_js(js, Value::Int(-2)).unwrap(), u32::MAX - 1);
    assert_eq!(u32::from_js(js, Value::Float(f64::INFINITY)).unwrap(), 0);
    assert!(f64::from_js(js, string("x")).unwrap().is_nan());
    assert!(!bool::from_js(js, string("")).unwrap());
    assert!(bool::from_js(js, Value::Float(-1.0)).unwrap());
    // A lone surrogate becomes U+FFFD in a Rust string, and stays in a
    // JsString.
    let lone = js.eval("'a\\uD800b'").unwrap();
    assert_eq!(String::from_js(js, lone.clone()).unwrap(), "a\u{fffd}b");
    assert_eq!(
        JsString::from_js(js, lone).unwrap().utf16_units().count(),
        3
    );
    // A sparse array's holes read as undefined.
    let sparse = js.eval("[1, , 3]").unwrap();
    assert_eq!(
        Vec::<Option<i32>>::from_js(js, sparse).unwrap(),
        [Some(1), None, Some(3)]
    );
    let array_like = js.eval("({ length: 2, 0: 'a', 1: 'b' })").unwrap();
    assert_eq!(Vec::<String>::from_js(js, array_like).unwrap(), ["a", "b"]);
    assert_eq!(Option::<f64>::from_js(js, Value::Null).unwrap(), None);
    assert_eq!(
        Option::<f64>::from_js(js, Value::Int(0)).unwrap(),
        Some(0.0)
    );
    // Objects and callables.
    let object = js.eval("({})").unwrap();
    assert!(ObjectRef::from_js(js, object.clone()).is_ok());
    assert!(matches!(
        CallableRef::from_js(js, object),
        Err(RuntimeError::Exception(_))
    ));
    let function = js.eval("(function () {})").unwrap();
    assert!(CallableRef::from_js(js, function).is_ok());
    assert!(matches!(
        ObjectRef::from_js(js, Value::Int(1)),
        Err(RuntimeError::Exception(_))
    ));
    // A host datum, and a value of another type.
    let host = js
        .new_host_object(Counter(std::cell::Cell::new(3)), None)
        .unwrap();
    let counter = Rc::<Counter>::from_js(js, Value::Object(host.clone())).unwrap();
    assert_eq!(counter.0.get(), 3);
    let Err(RuntimeError::Exception(error)) = Rc::<String>::from_js(js, Value::Object(host)) else {
        panic!("a wrong host type converted");
    };
    let message = js.runtime().print_value(&error).unwrap();
    assert!(
        message.starts_with("TypeError: String object expected"),
        "{message}"
    );
}

#[test]
fn into_js_makes_javascript_values() {
    let (_, mut context) = runtime();
    let js = &mut context;
    assert_eq!(().into_js(js).unwrap(), Value::Undefined);
    assert_eq!(true.into_js(js).unwrap(), Value::Bool(true));
    assert_eq!(7_i32.into_js(js).unwrap(), Value::Int(7));
    assert_eq!(u32::MAX.into_js(js).unwrap(), Value::Float(4294967295.0));
    assert_eq!(2.0_f64.into_js(js).unwrap(), Value::Int(2));
    assert_eq!("s".into_js(js).unwrap(), string("s"));
    assert_eq!(String::from("t").into_js(js).unwrap(), string("t"));
    assert_eq!(None::<i32>.into_js(js).unwrap(), Value::Undefined);
    assert_eq!(Some(1).into_js(js).unwrap(), Value::Int(1));
    let array = vec![Some(1), None].into_js(js).unwrap();
    assert_eq!(
        js.runtime().print_value(&array).unwrap(),
        "[ 1, undefined ]"
    );
    let failed: Result<i32, RuntimeError> = Err(RuntimeError::Invariant("x"));
    assert_eq!(failed.into_js(js), Err(RuntimeError::Invariant("x")));
}

#[test]
fn call_and_construct_pass_every_argument_few_or_many() {
    let (_runtime, context) = runtime();
    let Value::Object(function) = context
        .eval("(function F() { var s = [].join.call(arguments); if (new.target) this.s = s; return s; })")
        .unwrap()
    else {
        panic!("a function")
    };
    let function = context.as_callable(&function).unwrap().unwrap();
    let key = context.runtime().intern_property_key("s").unwrap();
    for count in [0, 1, 4, 8, 9, 20] {
        let arguments: Vec<Value> = (0..count).map(Value::Int).collect();
        let expected = (0..count)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let Value::String(called) = context
            .call(&function, Value::Undefined, &arguments)
            .unwrap()
        else {
            panic!("a string")
        };
        assert_eq!(called.to_utf8_lossy(), expected, "call with {count}");
        let Value::Object(made) = context.construct(&function, &arguments).unwrap() else {
            panic!("an object")
        };
        let Value::String(constructed) = context.get_property(&made, &key).unwrap() else {
            panic!("a string")
        };
        assert_eq!(
            constructed.to_utf8_lossy(),
            expected,
            "construct with {count}"
        );
    }
}

#[test]
fn ordinary_objects_are_told_from_exotic_ones() {
    let (runtime, context) = runtime();
    let object_of = |text: &str| match context.eval(text).unwrap() {
        Value::Object(object) => object,
        other => panic!("not an object: {other:?}"),
    };
    for text in [
        "({a: 1})",
        "[1, 2]",
        "(function () {})",
        "({get a() { return 1 }})",
    ] {
        assert!(
            runtime.is_ordinary_object(&object_of(text)).unwrap(),
            "{text}"
        );
    }
    for text in ["new Proxy({}, {})", "new String('s')", "new Uint8Array(2)"] {
        assert!(
            !runtime.is_ordinary_object(&object_of(text)).unwrap(),
            "{text}"
        );
    }
}

#[test]
fn plain_objects_are_made_and_read_in_one_step() {
    use quickjs_oxide::engine::api::core::{InitValue, PropertyKey};
    let (runtime, context) = runtime();
    let key = |text: &str| PropertyKey::from_js_string(JsString::try_from_utf8(text).unwrap());
    let text = |text: &str| Value::String(JsString::try_from_utf8(text).unwrap());
    // a setter on Object.prototype does not run for a data property made in one step
    context
        .eval("Object.defineProperty(Object.prototype, 'b', {set(v) { globalThis.ran = v }, configurable: true})")
        .unwrap();
    let made = runtime
        .new_object_from(&[
            (key("a"), Value::Int(1).into()),
            (key("b"), InitValue::Text("two")),
            (key("a"), Value::Int(3).into()),
        ])
        .unwrap();
    let show = match context
        .eval("(o) => JSON.stringify(o) + ' ' + typeof globalThis.ran")
        .unwrap()
    {
        Value::Object(object) => runtime.as_callable(&object).unwrap().expect("a function"),
        other => panic!("not a function: {other:?}"),
    };
    let cx = runtime.context();
    assert_eq!(
        cx.call(&show, Value::Undefined, &[Value::Object(made.clone())])
            .unwrap(),
        text(r#"{"a":3,"b":"two"} undefined"#)
    );
    let object_prototype = runtime.get_prototype_of(&made).unwrap();
    let entries = runtime
        .plain_own_data(&made, object_prototype.as_ref())
        .unwrap()
        .expect("a plain object");
    let read: Vec<(Option<JsString>, Value, bool)> = entries
        .into_iter()
        .map(|entry| (entry.key.to_js_string(), entry.value, entry.enumerable))
        .collect();
    assert_eq!(
        read,
        vec![
            (JsString::try_from_utf8("a").ok(), Value::Int(3), true),
            (JsString::try_from_utf8("b").ok(), text("two"), true),
        ]
    );
    let object_of = |source: &str| match context.eval(source).unwrap() {
        Value::Object(object) => object,
        other => panic!("not an object: {other:?}"),
    };
    let hidden = object_of("Object.defineProperty({x: 1}, 'y', {value: 2})");
    let hidden = runtime
        .plain_own_data(&hidden, object_prototype.as_ref())
        .unwrap()
        .expect("a plain object");
    assert_eq!(
        hidden
            .iter()
            .map(|entry| entry.enumerable)
            .collect::<Vec<_>>(),
        [true, false]
    );
    for source in [
        "({get a() { return 1 }})",
        "Object.create(null)",
        "[1]",
        "new Proxy({}, {})",
        "new Map()",
        "(function () {})",
    ] {
        assert!(
            runtime
                .plain_own_data(&object_of(source), object_prototype.as_ref())
                .unwrap()
                .is_none(),
            "{source}"
        );
    }
    assert_eq!(
        runtime.dense_array_values(&object_of("[1, 'x']")).unwrap(),
        Some(vec![Value::Int(1), text("x")])
    );
    let made = runtime
        .new_array_from_inits(&[InitValue::Text("é ☃"), Value::Null.into()])
        .unwrap();
    assert_eq!(
        runtime.dense_array_values(&made).unwrap(),
        Some(vec![text("é ☃"), Value::Null])
    );
    for source in [
        "[1, , 3]",
        "Object.defineProperty([1], 0, {get() { return 2 }})",
        "({length: 0})",
        "new Proxy([], {})",
    ] {
        assert!(
            runtime
                .dense_array_values(&object_of(source))
                .unwrap()
                .is_none(),
            "{source}"
        );
    }
}

#[test]
fn an_index_key_is_read_as_a_number() {
    use quickjs_oxide::engine::api::core::PropertyKey;
    let key = |text: &str| PropertyKey::from_js_string(JsString::try_from_utf8(text).unwrap());
    assert_eq!(key("7").as_index(), Some(7));
    assert_eq!(PropertyKey::index(42).as_index(), Some(42));
    for text in ["07", "x", "", "4294967295", "-1"] {
        assert_eq!(key(text).as_index(), None, "{text}");
    }
}

#[test]
fn a_text_argument_is_read_as_rust_text() {
    use quickjs_oxide::engine::api::core::{FunctionOptions, Scope};
    let (runtime, context) = runtime();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let into = Rc::clone(&seen);
    let function = context
        .new_function(
            FunctionOptions::new("texts"),
            move |scope: &mut Scope<'_>| {
                for index in 0..scope.argc() {
                    let lifted = match scope.arg(index) {
                        Value::String(text) => Some(text.to_utf8_lossy()),
                        _ => None,
                    };
                    let text = scope.arg_text(index);
                    assert_eq!(text, lifted);
                    into.borrow_mut().push(text);
                }
                Ok(Value::Undefined)
            },
        )
        .unwrap();
    let args = match context
        .eval(r"['ascii', 'caf\u00e9', '\u2603', '\ud800', 7, 'a' + 'b'.repeat(3)]")
        .unwrap()
    {
        Value::Object(array) => runtime.dense_array_values(&array).unwrap().unwrap(),
        other => panic!("not an array: {other:?}"),
    };
    context.call(&function, Value::Undefined, &args).unwrap();
    assert_eq!(
        *seen.borrow(),
        [
            Some("ascii".to_string()),
            Some("café".to_string()),
            Some("☃".to_string()),
            Some("\u{fffd}".to_string()),
            None,
            Some("abbb".to_string()),
        ]
    );
}

#[test]
fn a_key_used_again_reads_the_same_property_across_collections() {
    use quickjs_oxide::engine::api::core::PropertyKey;
    let (runtime, context) = runtime();
    let key = PropertyKey::from_js_string(JsString::try_from_utf8("someKeyName").unwrap());
    let other = PropertyKey::from_js_string(JsString::try_from_utf8("someOtherName").unwrap());
    let cx = runtime.context();
    for round in 0..4 {
        let object = cx.new_object().unwrap();
        cx.set_property(&object, &key, Value::Int(round)).unwrap();
        cx.set_property(&object, &other, Value::Int(-round))
            .unwrap();
        // a collection may free the atoms between uses; the key interns again
        runtime.run_gc().unwrap();
        assert_eq!(cx.get_property(&object, &key).unwrap(), Value::Int(round));
        assert_eq!(
            cx.get_property(&object, &other).unwrap(),
            Value::Int(-round)
        );
        let seen = match context
            .eval("(o) => o.someKeyName * 10 + (o.someOtherName || 0)")
            .unwrap()
        {
            Value::Object(function) => runtime.as_callable(&function).unwrap().unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            context
                .call(&seen, Value::Undefined, &[Value::Object(object)])
                .unwrap(),
            Value::Int(round * 10 - round)
        );
    }
}

#[test]
fn a_string_is_compared_with_rust_text() {
    let text = |source: &str| JsString::try_from_utf8(source).unwrap();
    assert!(text("abc").eq_str("abc"));
    assert!(!text("abc").eq_str("abd"));
    assert!(!text("abc").eq_str("ab"));
    assert!(text("café").eq_str("café"));
    assert!(text("☃x").eq_str("☃x"));
    assert!(!text("caf").eq_str("café"));
    assert!(text("").eq_str(""));
}

#[test]
fn a_plain_objects_properties_are_shown_with_strings_borrowed() {
    use quickjs_oxide::engine::api::core::{DataRef, TextRef};
    let (runtime, context) = runtime();
    let object_of = |source: &str| match context.eval(source).unwrap() {
        Value::Object(object) => object,
        other => panic!("not an object: {other:?}"),
    };
    let object = object_of(
        "Object.defineProperty({a: 'ascii', b: 'caf\\u00e9', c: '\\u2603', d: 4, f() {}, o: {}}, 'h', {value: 'x'})",
    );
    let prototype = runtime.get_prototype_of(&object).unwrap();
    let mut seen = Vec::new();
    let all = runtime
        .visit_plain_own_data(&object, prototype.as_ref(), &mut |property| {
            let name = property.key.to_js_string().unwrap().to_utf8_lossy();
            let shown = match property.value {
                DataRef::Text(text) => {
                    assert!(matches!(
                        (name.as_str(), text),
                        ("a" | "b" | "h", TextRef::Latin1(_)) | ("c", TextRef::Utf16(_))
                    ));
                    assert!(text.eq_str(&text.to_string_lossy()));
                    format!("text {}", text.to_string_lossy())
                }
                DataRef::Callable => "callable".to_string(),
                DataRef::Value(Value::Object(_)) => "object".to_string(),
                DataRef::Value(value) => format!("{value:?}"),
            };
            seen.push(format!("{name} {} {shown}", property.enumerable));
            true
        })
        .unwrap();
    assert_eq!(all, Some(true));
    assert_eq!(
        seen,
        [
            "a true text ascii",
            "b true text café",
            "c true text ☃",
            "d true Int(4)",
            "f true callable",
            "o true object",
            "h false text x",
        ]
    );
    let mut count = 0;
    assert_eq!(
        runtime
            .visit_plain_own_data(&object, prototype.as_ref(), &mut |_| {
                count += 1;
                count < 2
            })
            .unwrap(),
        Some(false)
    );
    for source in ["({get a() { return 1 }})", "[1]", "Object.create(null)"] {
        assert_eq!(
            runtime
                .visit_plain_own_data(&object_of(source), prototype.as_ref(), &mut |_| true)
                .unwrap(),
            None,
            "{source}"
        );
    }
}

/// The shape walk: the text keys borrowed, the order of `[[OwnPropertyKeys]]`
/// (a symbol after the strings), a dictionary-mode object in its order,
/// and `None` where an element, an accessor, a symbol (for the text visit)
/// or another prototype is met.
#[test]
fn a_plain_objects_text_keys_and_an_arrays_elements_are_shown_in_place() {
    use quickjs_oxide::engine::api::core::DataRef;
    let (runtime, context) = runtime();
    let object_of = |source: &str| match context.eval(source).unwrap() {
        Value::Object(object) => object,
        other => panic!("not an object: {other:?}"),
    };
    let shown = |value: DataRef<'_>| match value {
        DataRef::Text(text) => format!("'{}'", text.to_string_lossy()),
        DataRef::Callable => "callable".to_string(),
        DataRef::Value(Value::Object(_)) => "object".to_string(),
        DataRef::Value(value) => format!("{value:?}"),
    };
    let object = object_of("({name: 'caf\\u00e9', qty: 2, f() {}, o: {}, '\\u2603': null})");
    let prototype = runtime.get_prototype_of(&object).unwrap();
    let mut seen = Vec::new();
    let all = runtime
        .visit_plain_own_text(&object, prototype.as_ref(), &mut |property| {
            seen.push(format!(
                "{}={}{}",
                property.key.to_string_lossy(),
                shown(property.value),
                if property.enumerable { "" } else { " hidden" }
            ));
            true
        })
        .unwrap();
    assert_eq!(all, Some(true));
    assert_eq!(
        seen,
        [
            "name='café'",
            "qty=Int(2)",
            "f=callable",
            "o=object",
            "☃=Null"
        ]
    );
    // Deleted and added again: a dictionary-mode object, in its order.
    let edited = object_of(
        "var e = {a: 1, b: 2, c: 3}; delete e.b; e.d = 4; Object.defineProperty(e, 'h', {value: 5}); e",
    );
    let mut keys = Vec::new();
    runtime
        .visit_plain_own_text(&edited, prototype.as_ref(), &mut |property| {
            keys.push(format!(
                "{}{}",
                property.key.to_string_lossy(),
                property.enumerable
            ));
            true
        })
        .unwrap();
    assert_eq!(keys, ["atrue", "ctrue", "dtrue", "hfalse"]);
    // The key-lifting visit keeps a symbol, after the strings.
    let symbolic = object_of("({a: 1, [Symbol('s')]: 2, b: 3})");
    let mut order = Vec::new();
    assert_eq!(
        runtime
            .visit_plain_own_data(&symbolic, prototype.as_ref(), &mut |property| {
                order.push(match property.key.to_js_string() {
                    Some(name) => name.to_utf8_lossy(),
                    None => "symbol".to_string(),
                });
                true
            })
            .unwrap(),
        Some(true)
    );
    assert_eq!(order, ["a", "b", "symbol"]);
    for source in [
        "({a: 1, [Symbol('s')]: 2})",
        "({0: 'x', a: 1})",
        "({get a() { return 1 }})",
        "[1]",
        "Object.create(null)",
        "({4294967294: 1})",
    ] {
        assert_eq!(
            runtime
                .visit_plain_own_text(&object_of(source), prototype.as_ref(), &mut |_| true)
                .unwrap(),
            None,
            "{source}"
        );
    }
    // An array's elements, strings borrowed, with no list of values.
    let mut elements = Vec::new();
    assert_eq!(
        runtime
            .visit_dense_array(
                &object_of("[1, 'x\\u2603', {}, () => 1, null, 2.5]"),
                &mut |value| {
                    elements.push(shown(value));
                    true
                }
            )
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        elements,
        ["Int(1)", "'x☃'", "object", "callable", "Null", "Float(2.5)"]
    );
    let mut count = 0;
    assert_eq!(
        runtime
            .visit_dense_array(&object_of("[1, 2, 3]"), &mut |_| {
                count += 1;
                count < 2
            })
            .unwrap(),
        Some(false)
    );
    for source in [
        "[1, , 3]",
        "({0: 1, length: 1})",
        "var s = []; s[100000] = 1; s",
    ] {
        assert_eq!(
            runtime
                .visit_dense_array(&object_of(source), &mut |_| true)
                .unwrap(),
            None,
            "{source}"
        );
    }
    assert_eq!(
        runtime
            .visit_dense_array(&object_of("[]"), &mut |_| true)
            .unwrap(),
        Some(true)
    );
}

#[test]
fn nested_plain_objects_and_arrays_are_made_in_one_step() {
    use quickjs_oxide::engine::api::core::{InitValue, PropertyKey};
    let (runtime, context) = runtime();
    let key = |text: &str| PropertyKey::from_js_string(JsString::try_from_utf8(text).unwrap());
    let rows: Vec<InitValue<'_>> = (0..50)
        .map(|index| {
            InitValue::Object(vec![
                (key("id"), InitValue::Text("row")),
                (key("n"), Value::Int(index).into()),
                (
                    key("tags"),
                    InitValue::Array(vec![InitValue::Text("a"), InitValue::Array(vec![])]),
                ),
            ])
        })
        .collect();
    let made = runtime
        .new_object_from(&[
            (key("rows"), InitValue::Array(rows)),
            (key("x"), InitValue::Object(vec![])),
        ])
        .unwrap();
    // a collection after the call keeps what the one handle reaches
    runtime.run_gc().unwrap();
    let show = match context
        .eval("(o) => o.rows.length + ' ' + o.rows[49].n + ' ' + JSON.stringify(o.rows[3]) + ' ' + JSON.stringify(o.x)")
        .unwrap()
    {
        Value::Object(object) => runtime.as_callable(&object).unwrap().unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        context
            .call(&show, Value::Undefined, &[Value::Object(made)])
            .unwrap(),
        Value::String(
            JsString::try_from_utf8(r#"50 49 {"id":"row","n":3,"tags":["a",[]]} {}"#).unwrap()
        )
    );
}

#[test]
fn a_propertys_host_datum_is_read_with_no_handle() {
    use quickjs_oxide::engine::api::core::{FunctionOptions, PropertyKey, Scope};
    let (runtime, context) = runtime();
    let key = PropertyKey::from_js_string(JsString::try_from_utf8("$held").unwrap());
    let cx = runtime.context();
    let held = cx.new_host_object(String::from("datum"), None).unwrap();
    let holder = cx.new_object().unwrap();
    cx.set_property(&holder, &key, Value::Object(held)).unwrap();
    assert_eq!(
        cx.property_host_data::<String>(&holder, &key)
            .unwrap()
            .as_deref()
            .map(String::as_str),
        Some("datum")
    );
    assert!(
        cx.property_host_data::<i32>(&holder, &key)
            .unwrap()
            .is_none()
    );
    let seen = Rc::new(RefCell::new(Vec::new()));
    let into = Rc::clone(&seen);
    let read_key = key.clone();
    let function = context
        .new_function(
            FunctionOptions::new("read"),
            move |scope: &mut Scope<'_>| {
                for index in 0..scope.argc() {
                    let found = scope.arg_property_host_data::<String>(index, &read_key)?;
                    into.borrow_mut().push(found.map(|text| (*text).clone()));
                }
                Ok(Value::Undefined)
            },
        )
        .unwrap();
    let other = cx.new_object().unwrap();
    context
        .call(
            &function,
            Value::Undefined,
            &[Value::Object(holder), Value::Object(other), Value::Int(3)],
        )
        .unwrap();
    assert_eq!(*seen.borrow(), [Some("datum".to_string()), None, None]);
}

/// A host object that declares the bytes it holds outside the heap: a
/// script that drops them collects as it goes; one that keeps them past the
/// cap catches the out-of-memory error JavaScript allocation raises; the
/// bytes leave `external_bytes` when the objects are collected; a resize
/// changes them in place.
#[test]
#[cfg_attr(
    feature = "gc-stress",
    ignore = "a collection at every allocation makes filling 32 MiB take minutes"
)]
fn sized_host_objects_count_toward_the_trigger_and_the_cap() {
    const MIB: usize = 1 << 20;
    let runtime = Runtime::with_options(RuntimeOptions {
        heap: HeapLimits {
            max_bytes: 32 * MIB,
        },
        ..RuntimeOptions::default()
    });
    let context = runtime.context();
    let global = context.global_object().unwrap();
    context
        .define_function(&global, "tensor", 1, |scope: &mut Scope<'_>| {
            let mib = scope_number(scope.arg(0)) as usize;
            let tensor = scope.new_host_object_sized(vec![0_u8; 16], None, mib * MIB)?;
            Ok(Value::Object(tensor))
        })
        .unwrap();
    context
        .define_function(&global, "resize", 2, |scope: &mut Scope<'_>| {
            let Value::Object(tensor) = scope.arg(0) else {
                return Err(scope.throw_error(NativeErrorKind::Type, "not an object"));
            };
            let mib = scope_number(scope.arg(1)) as usize;
            Ok(Value::Bool(scope.set_host_object_size(&tensor, mib * MIB)?))
        })
        .unwrap();
    let before = runtime.gc_stats().unwrap().collections;
    // 1 GiB declared, a mebibyte at a time, none of it kept.
    context
        .eval("for (let i = 0; i < 1024; i++) tensor(1);")
        .unwrap();
    assert!(runtime.gc_stats().unwrap().collections - before >= 32);
    assert!(runtime.external_bytes().unwrap() <= 32 * MIB);
    assert_eq!(
        text(
            &context
                .eval(
                    "var keep = []; \
                     try { for (;;) keep.push(tensor(1)); } catch (e) { String(e) }"
                )
                .unwrap()
        ),
        "InternalError: out of memory"
    );
    let kept = scope_number(context.eval("keep.length").unwrap()) as usize;
    assert!((16..32).contains(&kept), "{kept} MiB kept");
    assert_eq!(runtime.external_bytes().unwrap(), kept * MIB);
    assert_eq!(runtime.memory_report().unwrap().external_bytes, kept * MIB);
    // Growing one past the cap throws the same error and changes nothing.
    assert_eq!(
        text(
            &context
                .eval("try { resize(keep[0], 64) } catch (e) { String(e) }")
                .unwrap()
        ),
        "InternalError: out of memory"
    );
    assert_eq!(runtime.external_bytes().unwrap(), kept * MIB);
    assert_eq!(
        context.eval("resize(keep[0], 0) && resize({}, 1)").unwrap(),
        Value::Bool(false)
    );
    assert_eq!(runtime.external_bytes().unwrap(), (kept - 1) * MIB);
    let first = match context.eval("keep[1]").unwrap() {
        Value::Object(object) => object,
        other => panic!("{other:?}"),
    };
    assert_eq!(context.host_object_size(&first).unwrap(), Some(MIB));
    assert_eq!(context.host_object_size(&global).unwrap(), None);
    drop(first);
    context.eval("keep = null;").unwrap();
    runtime.run_gc().unwrap();
    assert_eq!(runtime.external_bytes().unwrap(), 0);
}

mod array_slice_large {
    //! `Array.prototype.slice` on arrays far past `ArrayCreate`'s up-front
    //! reserve of 65,536 element slots. The sizes straddling the reserve are in
    //! `core/tests/corpus/array_slice_large.js`; these are too long for a run
    //! that collects at every allocation.

    use quickjs_oxide::engine::api::core::{Runtime, Value};
    use quickjs_oxide_host::SystemHost;

    fn eval_string(program: &str) -> String {
        let runtime = Runtime::new_with_host_services(SystemHost::default());
        let context = runtime.new_context().expect("create context");
        match context.eval(program) {
            Ok(Value::String(value)) => value.to_utf8_lossy(),
            Ok(other) => panic!("expected a string completion, got {other:?}"),
            Err(error) => panic!("evaluation failed: {error}"),
        }
    }

    fn check_size(n: u32) {
        let program = format!(
            r#"
            function same(b, from, count) {{
              if (b.length !== count) return 'length ' + b.length;
              for (var i = 0; i < count; i++) {{
                if (!(i in b) || b[i] !== from + i) return 'at ' + i + ': ' + b[i];
              }}
              return 'ok';
            }}
            var n = {n};
            var a = new Array(n);
            for (var i = 0; i < n; i++) a[i] = i;
            var out = [
              same(a.slice(0), 0, n),
              same(a.slice(1), 1, n - 1),
              same(a.slice(0, 10), 0, 10),
              same(a.slice(n - 70000, n - 1), n - 70000, 69999),
              same(a.slice(-65537), n - 65537, 65537),
            ];
            var f = new Array(n).fill(1).slice(1);
            out.push(f.length, f[f.length - 1], f.includes(undefined));
            var h = new Array(n); h[0] = 'first'; h[n - 1] = 'last';
            var hs = h.slice(0);
            out.push(hs.length, hs[0], hs[n - 1], 1 in hs, (n - 2) in hs);
            var t = new Array(n); t[0] = 'only';
            var ts = t.slice(0);
            out.push(ts.length, ts[0], (n - 1) in ts);
            ts[n - 1] = 'grown';
            out.push(ts[n - 1], ts.length);
            out.join(' ');
            "#
        );
        let m = n - 1;
        assert_eq!(
            eval_string(&program),
            format!(
                "ok ok ok ok ok {m} 1 false {n} first last false false {n} only false grown {n}"
            ),
            "n = {n}"
        );
    }

    #[test]
    #[cfg_attr(
        feature = "gc-stress",
        ignore = "gc-stress collects at every allocation"
    )]
    fn slice_of_100_000_elements_keeps_every_element() {
        check_size(100_000);
    }

    #[test]
    #[cfg_attr(
        feature = "gc-stress",
        ignore = "gc-stress collects at every allocation"
    )]
    fn slice_of_1_000_000_elements_keeps_every_element() {
        check_size(1_000_000);
    }

    #[test]
    #[cfg_attr(
        feature = "gc-stress",
        ignore = "gc-stress collects at every allocation"
    )]
    fn slice_of_19_670_425_elements_keeps_the_last_element() {
        let result = eval_string(
            r#"
            var n = 19670425;
            var big = new Array(n).fill(1);
            big[0] = 'first'; big[65536] = 'reserve'; big[n - 1] = 'last';
            var cut = big.slice(1);
            var copy = big.slice(0);
            [
              cut.length, cut[0], cut[65535], cut[cut.length - 1],
              cut.includes(undefined), cut.indexOf('last'),
              copy.length, copy[0], copy[n - 1], copy.includes(undefined),
              big.length, big[0], big[n - 1], big.includes(undefined),
            ].join(' ');
            "#,
        );
        assert_eq!(
            result,
            "19670424 1 reserve last false 19670423 \
             19670425 first last false \
             19670425 first last false"
        );
    }
}
