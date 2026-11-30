use std::cell::Cell;

use super::load_instance::MAX_WASM_STACK_SIZE;
use super::load_instance::WASM_PLUGIN_THREAD_STACK_SIZE;

/// What needs to be left for the host frames around a wasm call, along with
/// what the thread already used before its stack's start was recorded.
const HOST_STACK_SIZE: usize = 1024 * 1024;

thread_local! {
  static STACK_START: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Records where the stack of the current thread starts, which needs to be a
/// thread with a stack of `WASM_PLUGIN_THREAD_STACK_SIZE`.
pub fn record_thread_stack_start() {
  STACK_START.with(|start| start.set(Some(current_stack_address())));
}

/// Gets whether enough of the thread's stack is left to call into another
/// instance, which might use as much as `MAX_WASM_STACK_SIZE` before it runs
/// out of stack in a way that can be recovered from.
pub fn has_stack_for_instance() -> bool {
  // it's not known how much is left on other threads
  let Some(used) = used_stack_size() else {
    return false;
  };
  used + MAX_WASM_STACK_SIZE + HOST_STACK_SIZE <= WASM_PLUGIN_THREAD_STACK_SIZE
}

fn used_stack_size() -> Option<usize> {
  // the stack grows downwards on every platform that's supported (this
  // saturates because the start might have been recorded in a deeper frame)
  let start = STACK_START.with(|start| start.get())?;
  Some(start.saturating_sub(current_stack_address()))
}

#[inline(never)]
fn current_stack_address() -> usize {
  let value = 0u8;
  std::hint::black_box(&raw const value) as usize
}

#[cfg(test)]
mod test {
  use wasmtime::Val;

  use super::super::load_instance::WasmModuleCreator;
  use super::*;

  #[test]
  fn instance_runs_out_of_stack_safely_wherever_there_is_stack_for_it() {
    // calls the host once it's at the provided depth
    let outer_wasm = wat::parse_str(
      r#"(module
        (import "host" "call" (func $call))
        (func (export "dprint_plugin_version_4") (result i32) (i32.const 4))
        (func $f (export "run") (param i64) (result i64)
          (if (result i64) (i64.eqz (local.get 0))
            (then (call $call) (i64.const 0))
            (else (i64.add (call $f (i64.sub (local.get 0) (i64.const 1))) (local.get 0))))))"#,
    )
    .unwrap();
    // recurses until it runs out of stack
    let inner_wasm = wat::parse_str(
      r#"(module
        (func (export "dprint_plugin_version_4") (result i32) (i32.const 4))
        (func $f (export "run") (param i64) (result i64)
          (i64.add (call $f (i64.add (local.get 0) (i64.const 1))) (local.get 0))))"#,
    )
    .unwrap();
    let creator = WasmModuleCreator::default();
    let outer = creator.create_from_wasm_bytes(&outer_wasm).unwrap().inner().clone();
    let inner = creator.create_from_wasm_bytes(&inner_wasm).unwrap().inner().clone();

    run_on_thread(move || {
      record_thread_stack_start();
      let mut had_stack_count = 0;
      let mut no_stack_count = 0;
      for depth in (0..).step_by(2_000) {
        let mut store = wasmtime::Store::new(outer.engine(), None);
        let mut linker = wasmtime::Linker::new(outer.engine());
        let inner = inner.clone();
        linker
          .func_wrap("host", "call", move |mut caller: wasmtime::Caller<'_, Option<bool>>| {
            let has_stack = has_stack_for_instance();
            *caller.data_mut() = Some(has_stack);
            if has_stack {
              let mut store = wasmtime::Store::new(inner.engine(), ());
              let instance = wasmtime::Instance::new(&mut store, &inner, &[]).unwrap();
              let run = instance.get_func(&mut store, "run").unwrap();
              let err = run.call(&mut store, &[Val::I64(0)], &mut [Val::I64(0)]).unwrap_err();
              assert_eq!(err.downcast_ref::<wasmtime::Trap>(), Some(&wasmtime::Trap::StackOverflow));
            }
          })
          .unwrap();
        let instance = linker.instantiate(&mut store, &outer).unwrap();
        let run = instance.get_typed_func::<i64, i64>(&mut store, "run").unwrap();
        let result = run.call(&mut store, depth);
        match store.data() {
          Some(true) => had_stack_count += 1,
          Some(false) => no_stack_count += 1,
          // ran out of stack before getting to the host call
          None => {
            assert!(result.is_err());
            break;
          }
        }
      }
      // ensure this tested both sides of the limit
      assert!(had_stack_count > 5, "{had_stack_count}");
      assert!(no_stack_count > 5, "{no_stack_count}");
    });
  }

  #[test]
  fn no_stack_for_instance_on_unknown_thread() {
    run_on_thread(|| {
      assert!(!has_stack_for_instance());
      record_thread_stack_start();
      assert!(has_stack_for_instance());
    });
  }

  fn run_on_thread(action: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
      .stack_size(WASM_PLUGIN_THREAD_STACK_SIZE)
      .spawn(action)
      .unwrap()
      .join()
      .unwrap();
  }
}
