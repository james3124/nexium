//! SPIKE — Phase 0 gate for `docs/V8_CDP_PLAN.md` (do not ship).
//!
//! Verifies, against the pinned `v8` crate 130.0.7 (see the
//! `rusty_v8` alias in `Cargo.toml`):
//!
//! 1. V8 initialization, isolate + context creation, classic script
//!    evaluation (`1 + 1`, a string literal).
//! 2. A module with top-level await: compile/link/instantiate/evaluate,
//!    microtask checkpoint, then read back the awaited global.
//! 3. Watchdog termination: an infinite-loop script in a second isolate
//!    is killed from another thread via
//!    `IsolateHandle::terminate_execution`, and the termination is
//!    observed (`TryCatch::has_terminated`).
//!
//! The real code is behind `#[cfg(feature = "v8")]` (a crate-level
//! `#![cfg(feature = "v8")]` would delete `main` entirely when the
//! feature is off, so the disabled case gets its own `main` below).
//! This file was authored without a Cargo build (parent runs the spike
//! build); API-shape risks are listed in the parent report — expect to
//! adjust the module resolve closure and/or TryCatch scope coercions.
//! Building with `--features v8` downloads a prebuilt static V8
//! archive for the host target; targets without a prebuilt will fail
//! at build-script/link time (that is a Phase 0 gate finding, not a
//! code bug).

#[cfg(not(feature = "v8"))]
fn main() {
    println!("v8_spike: the `v8` feature is disabled; nothing to run.");
    println!("           rebuild with: cargo run --features v8 --example v8_spike");
}

#[cfg(feature = "v8")]
fn main() {
    if !spike::run() {
        println!("v8_spike: SPIKE FAILED (see lines above)");
        std::process::exit(1);
    }
    println!("v8_spike: SPIKE PASS");
}

#[cfg(feature = "v8")]
mod spike {
    use std::sync::mpsc;
    use std::time::Duration;

    // The dependency is aliased `rusty_v8` in Cargo.toml
    // (`package = "v8"`); upstream examples spell paths `v8::...`.
    use rusty_v8 as v8;

    /// Compile + run classic script `code`, returning `String(value)`
    /// (JS semantics) on success. `None` means compile/run produced no
    /// value — inspect the surrounding `TryCatch` for the exception,
    /// or for watchdog termination.
    fn eval_to_string(scope: &mut v8::HandleScope<'_>, code: &str) -> Option<String> {
        let source = v8::String::new(scope, code)?;
        let script = v8::Script::compile(scope, source, None)?;
        let value = script.run(scope)?;
        let text = value.to_string(scope)?;
        Some(text.to_rust_string_lossy(scope))
    }

    /// Print the exception currently caught by `tc`, if any. Takes the
    /// concrete TryCatch inline at call sites by generic scope rather
    /// than by helper signature (scope-type spelling is version-fragile).
    macro_rules! print_caught {
        ($tc:expr) => {
            if $tc.has_caught() {
                match $tc.exception() {
                    Some(exception) => {
                        let rendered = exception
                            .to_string($tc)
                            .map(|text| text.to_rust_string_lossy($tc))
                            .unwrap_or_else(|| "<exception not stringifiable>".to_owned());
                        println!("  exception: {rendered}");
                    }
                    None => println!("  exception: <no JS representation> (termination?)"),
                }
            }
        };
    }

    pub fn run() -> bool {
        let mut ok = true;

        // --- V8 / platform init (once per process) -------------------
        let platform = v8::new_default_platform(0, false).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
        println!("v8_spike: V8 version string = {}", v8::VERSION_STRING);

        // --- Isolate 1: classic scripts + module with TLA ------------
        let isolate = &mut v8::Isolate::new(Default::default());
        let scope = &mut v8::HandleScope::new(isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        {
            let scope = &mut v8::TryCatch::new(scope);
            match eval_to_string(scope, "1 + 1") {
                Some(value) => {
                    println!("v8_spike: 1 + 1 = {value}");
                    ok &= value == "2";
                }
                None => {
                    println!("v8_spike: 1 + 1 produced no value");
                    print_caught!(scope);
                    ok = false;
                }
            }
        }

        {
            let scope = &mut v8::TryCatch::new(scope);
            match eval_to_string(scope, "'hello from v8'") {
                Some(value) => {
                    println!("v8_spike: 'hello from v8' = {value}");
                    ok &= value == "hello from v8";
                }
                None => {
                    println!("v8_spike: string literal produced no value");
                    print_caught!(scope);
                    ok = false;
                }
            }
        }

        {
            let scope = &mut v8::TryCatch::new(scope);
            let module_code =
                v8::String::new(scope, "globalThis.__tla = await Promise.resolve(21);")
                    .expect("module source string");
            let mut source = v8::script_compiler::Source::new(module_code, None);
            match v8::script_compiler::compile_module(scope, &mut source) {
                Some(module) => {
                    // No imports, so the resolve callback must never run;
                    // returning None (resolution failure) is the safe stub.
                    // SPIKE RISK: callback arity/return type spelling is
                    // the most version-sensitive line in this file.
                    let instantiated = module.instantiate_module(scope, |_, _, _, _| None);
                    println!("v8_spike: module instantiated = {instantiated:?}");
                    if instantiated == Some(true) {
                        println!(
                            "v8_spike: module is_graph_async (top-level await) = {}",
                            module.is_graph_async()
                        );
                        let evaluated = module.evaluate(scope);
                        println!(
                            "v8_spike: module evaluate returned a value/promise = {}",
                            evaluated.is_some()
                        );
                        // Drive the awaited continuation to completion.
                        scope.perform_microtask_checkpoint();
                        ok &= evaluated.is_some();
                    } else {
                        print_caught!(scope);
                        ok = false;
                    }
                }
                None => {
                    println!("v8_spike: module compile failed");
                    print_caught!(scope);
                    ok = false;
                }
            }
        }

        {
            let scope = &mut v8::TryCatch::new(scope);
            match eval_to_string(scope, "globalThis.__tla") {
                Some(value) => {
                    println!("v8_spike: globalThis.__tla after checkpoint = {value}");
                    ok &= value == "21";
                }
                None => {
                    println!("v8_spike: __tla readback produced no value");
                    print_caught!(scope);
                    ok = false;
                }
            }
        }
        drop(scope);
        drop(isolate);

        // --- Isolate 2: watchdog termination of an infinite loop -----
        {
            let isolate = &mut v8::Isolate::new(Default::default());
            // Thread-safe handle cloned to the watchdog thread; the
            // isolate itself is only ever touched on this thread.
            let handle = isolate.thread_safe_handle();
            let cancel_handle = handle.clone();
            let (starting_tx, starting_rx) = mpsc::channel::<()>();
            let watchdog = std::thread::spawn(move || {
                let _ = starting_rx.recv();
                std::thread::sleep(Duration::from_millis(200));
                let delivered = handle.terminate_execution();
                println!("v8_spike: [watchdog] terminate_execution -> {delivered}");
            });

            let scope = &mut v8::HandleScope::new(isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);

            let terminated = {
                let scope = &mut v8::TryCatch::new(scope);
                // Signal just before running so the watchdog delay is
                // measured from execution, not from compile time.
                let _ = starting_tx.send(());
                let result = eval_to_string(scope, "while (true) {}");
                let terminated = result.is_none() && scope.has_terminated();
                println!(
                    "v8_spike: infinite loop returned a value = {}, has_terminated = {}",
                    result.is_some(),
                    scope.has_terminated()
                );
                if !terminated {
                    print_caught!(scope);
                }
                terminated
            };

            let _ = watchdog.join();
            let _ = cancel_handle.cancel_terminate_execution();
            println!("v8_spike: watchdog terminated infinite loop = {terminated}");
            ok &= terminated;
            drop(scope);
            drop(isolate);
        }

        ok
    }
}
