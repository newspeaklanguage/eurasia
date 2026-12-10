// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.

//! Eurasia for the web: the wasm32 build with a JavaScript host.
//!
//! The exports are plain integer functions, needing no generated glue;
//! `web/eurasia.mjs` is the JavaScript side. A run goes:
//!
//! 1. `eurasia_buffer(n)` answers a buffer of `n` bytes in wasm memory, which
//!    the loader fills with a snapshot;
//! 2. `eurasia_start()` loads it and runs until the run is over or nothing
//!    can run before the next timer;
//! 3. while it answers [`WAITING`], the loader waits (without blocking the
//!    browser) until `eurasia_wakeup_nanos()` and calls `eurasia_resume()`.
//!
//! The VM reaches the host through imports from the module `eurasia`:
//! `print(ptr, len)`, `monotonic_nanos()`, `utc_nanos()`,
//! `random_bytes(ptr, len)`, and the host-object operations of the
//! call-based FFI (operation list, section 10): each operation's arguments
//! are staged one by one (`ffi_arg_*`), `ffi_perform(op, receiver)` performs
//! it and answers the result's tag, and `ffi_result_*` read the result.
//! A closure passed to the host arrives as a function (`ffi_arg_expat`);
//! calling it calls the export `eurasia_callback(expat)`, which reads the
//! call's arguments with `cb_arg_count()` and `cb_arg(i)` and stages its
//! result as an argument. A callback during a host operation is a sub-step
//! of the running turn; one while the VM is idle starts a turn, after which
//! the loader resumes the VM.
//!
//! Recording (M7): `eurasia_record(n, k)` before `eurasia_start` records the
//! session (`eurasia_core::replay`), with a checkpoint after every `n`
//! allocations (0: none), keeping the last `k` checkpoints and the events
//! after the oldest of them (0: all), so that a long session's log stays
//! bounded; `eurasia_log()` then encodes the log so far into
//! the buffer, to be saved and replayed on the command line. A checkpoint
//! given to `eurasia_start` is restored into this new host and continues.
//!
//! Time travel (tier 1; newspeak's
//! `EURASIA_TIME_TRAVEL_DESIGN_2026-11-30.md`, section 6), in an instance
//! of its own, which runs no program and needs no host (`web/replay.mjs`
//! runs it in a Worker): `eurasia_timeline()` decodes the log in the buffer,
//! keeps it and answers its index (`Log::index_lines`, a line a moment); then
//! `eurasia_moment(p)` replays it to position `p` and answers the moment, a
//! checkpoint that a page restores to go on live from there. Both put their
//! answer in the buffer and return its length, or -1 when it failed, the
//! reason then in the buffer.
//!
//! Saving an image: when the program asks (`saveImage:`), the VM hands the
//! checkpoint to the import `save_image(name_ptr, name_len, ptr, len)`,
//! which copies the bytes out during the call and keeps them as the page
//! sees fit.

// `no_mangle` exports and the host imports are the unsafe constructs here.
#![allow(unsafe_code)]

use std::cell::RefCell;

use eurasia_core::host::{Host, HostCallbacks, HostError, HostOp, HostValue};
use eurasia_core::replay::{Log, record_callback, record_resume, record_run};
use eurasia_core::{BYTECODE_VERSION, Completion, KERNEL_VERSION, StopRule, Vm, VmError};
use eurasia_snapshot::{FORMAT_VERSION, moment, read_checkpoint, stop, write_image};

/// `eurasia_start` and `eurasia_resume`: the run is over; the entry returned.
pub const RETURNED: i32 = 0;
/// The program sent `vm exit:`; `eurasia_exit_code()` has the code.
pub const EXITED: i32 = 1;
/// Nothing can run before `eurasia_wakeup_nanos()`; then call `eurasia_resume()`.
pub const WAITING: i32 = 2;
/// The snapshot was refused or the VM failed; `eurasia_error()` says why.
pub const FAILED: i32 = -1;

/// The kernel version this VM implements.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_kernel_version() -> u32 {
    KERNEL_VERSION.into()
}

/// The bytecode version this VM implements.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_bytecode_version() -> u32 {
    BYTECODE_VERSION.into()
}

/// The snapshot format version this VM reads.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_snapshot_format_version() -> u32 {
    FORMAT_VERSION.into()
}

#[derive(Default)]
struct State {
    /// The buffer the loader fills (the snapshot), then the error message.
    buffer: Vec<u8>,
    vm: Option<Vm>,
    exit_code: i32,
    wakeup: u64,
    /// The session's log, when recording.
    log: Option<Log>,
    /// The checkpoint policy to record with.
    record_every: Option<u64>,
    /// How many checkpoints the log keeps (0: all).
    record_keep: u32,
    /// Activations of a method before it is compiled (0: never).
    jit: u32,
    /// Whether compiled modules name their functions (for profiles).
    jit_names: bool,
    /// Collect at the first safepoint after every this many allocations
    /// (the native host's `EURASIA_GC_STRESS`; 0: as usual).
    gc_stress: u32,
    /// The log a timeline was asked of ([`eurasia_timeline`]).
    timeline: Option<Log>,
    /// The last stop's allocation count, log position, hits so far and the
    /// hit stopped at ([`eurasia_stop`], [`eurasia_stop_info`]).
    stop_info: [u64; 4],
    /// Hand the thread of the moment `eurasia_start` restores to the
    /// program's debugger ([`eurasia_stop_on_start`]).
    stop_on_start: bool,
    /// The program's arguments, UTF-8, which the loader fills
    /// ([`eurasia_add_arg`]) before a fresh start.
    args: Vec<Vec<u8>>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    /// Whether the VM panicked. A panic aborts in the middle of a call that
    /// holds `STATE`, which stays borrowed, so every later entry would panic
    /// again ("already borrowed") and bury the first panic's message under
    /// copies of its own; after one, the entries answer failure instead.
    static PANICKED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    /// The VM's callback interface for each host operation now running,
    /// innermost last: a callback during one re-enters the VM through it.
    static CALLBACKS: RefCell<Vec<*mut (dyn HostCallbacks + 'static)>> =
        const { RefCell::new(Vec::new()) };
}

/// Calls expat `expat` from the host, with the arguments the host gives
/// (`cb_arg_count`, `cb_arg`). Stages the result (or, on failure, a
/// description) for the host and answers 0, or 1 when the callback failed.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_callback(expat: u32) -> i32 {
    if PANICKED.get() {
        imports::stage(&HostValue::String(String::from(
            "the VM stopped after a panic",
        )));
        return 1;
    }
    let args = imports::callback_arguments();
    let inner = CALLBACKS.with_borrow(|c| c.last().copied());
    let result = match inner {
        // SAFETY: the pointer is the VM's callback interface for the host
        // operation that is running further up this stack (it was pushed
        // when the operation began and is popped when it ends); the VM uses
        // it only through this call while the operation is suspended.
        Some(callbacks) => unsafe { (*callbacks).callback(&mut WebHost, expat, &args) },
        None => STATE.with_borrow_mut(|s| {
            let State { vm, log, .. } = s;
            match (vm.as_mut(), log.as_mut()) {
                (Some(vm), Some(log)) => record_callback(vm, &mut WebHost, log, expat, &args),
                (Some(vm), None) => vm.callback(&mut WebHost, expat, &args),
                (None, _) => Err(HostError::Dead),
            }
        }),
    };
    match result {
        Ok(v) => {
            imports::stage(&v);
            0
        }
        Err(e) => {
            let description = match e {
                HostError::Raised(m) => m,
                HostError::Dead => String::from("the expat is dead"),
                HostError::Unsupported => String::from("unsupported"),
            };
            imports::stage(&HostValue::String(description));
            1
        }
    }
}

/// A buffer of `length` bytes in wasm memory, for the loader to fill with a
/// snapshot before `eurasia_start`. It stays valid until the next call.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_buffer(length: usize) -> *mut u8 {
    STATE.with_borrow_mut(|s| {
        s.buffer = vec![0; length];
        s.buffer.as_mut_ptr()
    })
}

/// The length of the buffer (after a failure, of the error message in it).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_buffer_length() -> usize {
    STATE.with_borrow(|s| s.buffer.len())
}

/// The buffer's address (after a failure, the error message, UTF-8).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_error() -> *const u8 {
    STATE.with_borrow(|s| s.buffer.as_ptr())
}

/// The code the program exited with, after [`EXITED`].
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_exit_code() -> i32 {
    STATE.with_borrow(|s| s.exit_code)
}

/// Heap statistics, for measuring (not for programs): `which` 0 is the
/// number of objects, 1 the arena's words, 2 the collections so far, 3 the
/// expats that still name an object, 4 the expat numbers ever given out
/// (released ones included); at the last full clearing point, 5 the expats
/// only the host held, 6 the groups of them that weaken references and 7
/// those references (expat lifetime design, section 5), and 8 the reports
/// so far; -1 when there is
/// no VM or it is running.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_heap_stat(which: u32) -> f64 {
    STATE
        .try_with(|s| {
            let Ok(s) = s.try_borrow() else {
                return -1.0;
            };
            match (&s.vm, which) {
                (Some(vm), 0) => vm.heap.len() as f64,
                (Some(vm), 1) => vm.heap.words() as f64,
                (Some(vm), 2) => vm.collections() as f64,
                (Some(vm), 3) => vm.expat_counts().0 as f64,
                (Some(vm), 4) => vm.expat_counts().1 as f64,
                (Some(vm), 5) => vm.host_held_counts().0 as f64,
                (Some(vm), 6) => vm.host_held_counts().1 as f64,
                (Some(vm), 7) => vm.host_held_counts().2 as f64,
                (Some(vm), 8) => vm.host_held_counts().3 as f64,
                _ => -1.0,
            }
        })
        .unwrap_or(-1.0)
}

/// Adds a program argument of `length` bytes, before [`eurasia_start`]:
/// the address for the loader to fill it at (UTF-8).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_add_arg(length: usize) -> *mut u8 {
    STATE.with_borrow_mut(|s| {
        s.args.push(vec![0; length]);
        s.args.last_mut().expect("pushed").as_mut_ptr()
    })
}

/// Compiles methods at their `threshold`th activation (0: never), before
/// [`eurasia_start`] (newspeak/EURASIA_COMPILER_DESIGN_2026-11-19.md). Not
/// while recording: the recording host installs no code.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_jit(threshold: u32) {
    STATE.with_borrow_mut(|s| s.jit = threshold);
}

/// Names compiled methods' functions in their modules (for profiles),
/// before [`eurasia_start`].
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_jit_names(on: u32) {
    STATE.with_borrow_mut(|s| s.jit_names = on != 0);
}

/// Collects at the first safepoint after every `interval` allocations (0:
/// as usual), before [`eurasia_start`]: the stress test, with compiled code
/// too.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_gc_stress(interval: u32) {
    STATE.with_borrow_mut(|s| s.gc_stress = interval);
}

use eurasia_core::compiler::Regs;

/// Runs compiled code while the VM asks for it ([`Completion::Compiled`]).
fn trampoline(
    vm: &mut Vm,
    mut outcome: Result<Completion, VmError>,
) -> Result<Completion, VmError> {
    while let Ok(Completion::Compiled(code, block)) = outcome {
        vm.jit_publish_constants();
        vm.jit_publish();
        let regs = vm.jit_regs();
        let status = call_compiled(code, regs, block, vm);
        adopt_frames(vm);
        adopt_arena(vm);
        outcome = vm.continue_after_compiled(status, &mut WebHost);
    }
    outcome
}

/// Calls compiled function `code` (an index in this module's function
/// table, where the host's `install_code` put it) with the VM's address, its
/// registers' and the entry block `block`.
#[cfg(target_arch = "wasm32")]
fn call_compiled(code: u32, regs: *mut Regs, block: u32, vm: &mut Vm) -> i32 {
    // SAFETY: on wasm32 a function pointer is an index in the function
    // table, and `install_code` put a function of this type, `(i32, i32,
    // i32) -> i32`, at `code`. The VM is reached through the pointer only
    // while the compiled code runs; the reference is not used meanwhile.
    let f = unsafe {
        core::mem::transmute::<usize, extern "C" fn(*mut Vm, *mut Regs, u32) -> i32>(code as usize)
    };
    f(vm as *mut Vm, regs, block)
}

#[cfg(not(target_arch = "wasm32"))]
fn call_compiled(_code: u32, _regs: *mut Regs, _block: u32, _vm: &mut Vm) -> i32 {
    unreachable!("only wasm32 installs code")
}

/// The VM behind a compiled function's first argument.
///
/// SAFETY (for each `eurasia_rt_*`): compiled code passes the address
/// [`call_compiled`] gave it, of a VM no reference to which is in use while
/// the compiled code runs; each call borrows it only for its own duration.
fn vm_at<'a>(vm: *mut Vm) -> &'a mut Vm {
    unsafe { &mut *vm }
}

/// Sets the operand stack's height to `sp`: compiled code wrote the Values
/// below it, within the room `eurasia_rt_stack_base` reserved.
fn adopt_stack(vm: &mut Vm, sp: i32) {
    let stack = vm.operand_stack();
    assert!(sp as usize <= stack.capacity());
    // SAFETY: within the capacity, and every Value bit pattern is valid.
    unsafe { stack.set_len(sp as usize) };
}

/// Sets the frame count to what compiled code left (`Regs::frames_len`):
/// it pushed and popped frames itself, within the room
/// [`Vm::jit_publish`] reserved.
fn adopt_frames(vm: &mut Vm) {
    let n = vm.jit_frames_len();
    let frames = vm.frames_for_host();
    assert!(n <= frames.capacity());
    // SAFETY: within the capacity; every frame below `n` was written (by
    // the VM, or by compiled code, whole), and a frame is plain integers,
    // every bit pattern valid.
    unsafe { frames.set_len(n) };
}

/// Sets the arena's length to what compiled code left (`Regs::words_len`):
/// it allocated objects itself, within the room [`Vm::jit_publish`]
/// published; then the VM takes their sequence numbers and count.
fn adopt_arena(vm: &mut Vm) {
    let (words, n) = vm.arena_for_host();
    assert!(n <= words.capacity());
    // SAFETY: within the capacity; compiled code wrote every word below
    // `n` (whole objects), and every Value bit pattern is valid.
    unsafe { words.set_len(n) };
    vm.adopt_jit_allocation();
}

/// For a call from compiled code: the VM adopts the stack's height `sp` and
/// the frame count, runs `f`, and publishes what compiled code needs before
/// it goes on.
fn from_compiled(vm: *mut Vm, sp: i32, f: impl FnOnce(&mut Vm) -> i32) -> i32 {
    let vm = vm_at(vm);
    adopt_stack(vm, sp);
    adopt_frames(vm);
    adopt_arena(vm);
    let status = f(vm);
    vm.jit_publish();
    status
}

/// For compiled code: a send ([`Vm::compiled_send`]), the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_send(
    vm: *mut Vm,
    rule: i32,
    literal: i32,
    n: i32,
    next: i32,
    sp: i32,
) -> i32 {
    from_compiled(vm, sp, |vm| {
        vm.compiled_send(
            &mut WebHost,
            rule,
            literal as usize,
            n as usize,
            next as usize,
        )
    })
}

/// For compiled code: a local return, the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_ret(vm: *mut Vm, value: i64, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| {
        vm.compiled_return(eurasia_core::Value::from_bits(value as u64))
    })
}

/// For compiled code: the interpreter continues at `ip`, the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_interpret(vm: *mut Vm, ip: i32, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| vm.compiled_interpret(ip as usize))
}

/// For compiled code: the instruction at `ip` by the interpreter ([`Vm::compiled_step`]), the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_step(vm: *mut Vm, ip: i32, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| vm.compiled_step(&mut WebHost, ip as usize))
}

/// For compiled code: backward jumps against the interrupt poll ([`Vm::compiled_tick`]), the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_tick(vm: *mut Vm, ip: i32, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| vm.compiled_tick(ip as usize))
}

/// For compiled code: the closure push at `ip` ([`Vm::compiled_closure`]), the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_closure(vm: *mut Vm, ip: i32, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| vm.compiled_closure(ip as usize))
}

/// For compiled code: a non-local return of `value` ([`Vm::compiled_nlr`]), the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_nlr(vm: *mut Vm, value: i64, next: i32, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| {
        vm.compiled_nlr(
            &mut WebHost,
            eurasia_core::Value::from_bits(value as u64),
            next as usize,
        )
    })
}

/// For compiled code: a send its inline cache holds the target of ([`Vm::compiled_call`]), the stack at height `sp`.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_rt_call(vm: *mut Vm, target: i32, next: i32, sp: i32) -> i32 {
    from_compiled(vm, sp, |vm| {
        vm.compiled_call(&mut WebHost, target as u32 as usize, next as usize)
    })
}

/// The monotonic time to resume at, after [`WAITING`], in nanoseconds (an
/// f64, exact below 2^53).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_wakeup_nanos() -> f64 {
    STATE.with_borrow(|s| s.wakeup as f64)
}

/// Records the session that `eurasia_start` begins, with a checkpoint
/// after every `every` allocations (0: none), keeping the last `keep`
/// checkpoints (0: all).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_record(every: f64, keep: f64) {
    STATE.with_borrow_mut(|s| {
        s.record_every = Some(every as u64);
        s.record_keep = keep as u32;
    });
}

/// Encodes the log recorded so far into the buffer and answers its length
/// (0 when not recording); `eurasia_buffer_address()` is where it is.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_log() -> usize {
    STATE.with_borrow_mut(|s| {
        s.buffer = s.log.as_ref().map(Log::encode).unwrap_or_default();
        s.buffer.len()
    })
}

/// Diagnostic, between turns: what keeps the host references the VM's own
/// roots reach alive ([`Vm::retention_report`]), into the buffer (UTF-8);
/// answers its length.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_retention(head: u32, tail: u32, top: u32) -> usize {
    STATE.with_borrow_mut(|s| {
        let report = match &s.vm {
            Some(vm) => vm.retention_report(head as usize, tail as usize, top as usize),
            None => String::from("no VM"),
        };
        s.buffer = report.into_bytes();
        s.buffer.len()
    })
}

/// Time travel: decodes the log in the buffer and keeps it for
/// [`eurasia_moment`]; answers the length of its index, now in the buffer
/// (UTF-8, a line a moment), or -1 (the reason in the buffer).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_timeline() -> f64 {
    STATE.with_borrow_mut(|s| match Log::decode(&s.buffer) {
        Ok(log) => {
            let mut index = log.index_lines().join("\n");
            index.push('\n');
            s.buffer = index.into_bytes();
            s.timeline = Some(log);
            s.buffer.len() as f64
        }
        Err(e) => {
            fail(s, &format!("the log was refused: {}", e.0));
            -1.0
        }
    })
}

/// Time travel: replays the kept log to position `to` (a top-level event's,
/// or the end) from checkpoint `from`, or with `from` negative the last
/// checkpoint before `to`, and answers the length
/// of the moment, a checkpoint now in the buffer; or -1, the reason (a
/// divergence, a position that is no moment) in the buffer.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_moment(to: f64, from: f64) -> f64 {
    STATE.with_borrow_mut(|s| {
        let Some(log) = s.timeline.as_ref() else {
            fail(s, "no log: call eurasia_timeline first");
            return -1.0;
        };
        let stress = (s.gc_stress > 0).then_some(u64::from(s.gc_stress));
        let from = (from >= 0.0).then_some(from as u32);
        match moment(log, to as u64, from, stress, None) {
            Ok(m) => {
                s.buffer = m.image;
                s.buffer.len() as f64
            }
            Err(e) => {
                fail(s, &format!("{e}"));
                -1.0
            }
        }
    })
}

/// Time travel, tier 2: replays the kept log from its first checkpoint
/// until a rule stops it. The selector is in the buffer (UTF-8; empty: none,
/// then `at_allocation` is the rule); `hit` is the send stopped at (from 1),
/// or with `last_before` not negative, the last send before that allocation
/// count (a counting replay first: reverse-continue); `at_allocation` not
/// negative stops at the first safepoint there. Answers the moment's length
/// (now in the buffer), -2 when the log ended first, or -1 (the reason in
/// the buffer). [`eurasia_stop_info`] then tells where.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_stop(hit: f64, last_before: f64, at_allocation: f64) -> f64 {
    STATE.with_borrow_mut(|s| {
        let selector = String::from_utf8_lossy(&s.buffer).into_owned();
        let selector = (!selector.is_empty()).then_some(selector);
        let Some(log) = s.timeline.as_ref() else {
            fail(s, "no log: call eurasia_timeline first");
            return -1.0;
        };
        let stress = (s.gc_stress > 0).then_some(u64::from(s.gc_stress));
        let mut hit = hit as u64;
        if let (Some(sel), true) = (&selector, last_before >= 0.0) {
            let before = last_before as u64;
            let counting = StopRule {
                selector: Some(sel.clone()),
                hit: 0,
                at_allocation: Some(before),
            };
            match stop(log, counting, stress, None) {
                Ok(c) => hit = c.hits.iter().filter(|&&a| a < before).count() as u64,
                Err(e) => {
                    fail(s, &format!("{e}"));
                    return -1.0;
                }
            }
            if hit == 0 {
                s.stop_info = [0, 0, 0, 0];
                fail(s, &format!("no send of {sel} before allocation {before}"));
                return -2.0;
            }
        }
        let rule = StopRule {
            hit: if selector.is_some() { hit.max(1) } else { 0 },
            selector,
            at_allocation: (at_allocation >= 0.0).then_some(at_allocation as u64),
        };
        match stop(log, rule, stress, None) {
            Ok(found) => {
                s.stop_info = [
                    found.allocation,
                    found.position,
                    found.hits.len() as u64,
                    found.hits.len() as u64,
                ];
                match found.image {
                    Some(image) => {
                        s.buffer = image;
                        s.buffer.len() as f64
                    }
                    None => {
                        fail(
                            s,
                            &format!(
                                "the log ended before the stop ({} sends seen)",
                                found.hits.len()
                            ),
                        );
                        -2.0
                    }
                }
            }
            Err(e) => {
                fail(s, &format!("{e}"));
                -1.0
            }
        }
    })
}

/// After [`eurasia_stop`]: 0 the allocation count, 1 the log position, 2
/// the sends seen, 3 the send stopped at.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_stop_info(which: u32) -> f64 {
    STATE.with_borrow(|s| s.stop_info.get(which as usize).copied().unwrap_or(0) as f64)
}

/// Before [`eurasia_start`] on a moment a replay stopped at: the thread
/// there goes to the program's debugger (`Vm::stop_for_debugger`).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_stop_on_start() {
    STATE.with_borrow_mut(|s| s.stop_on_start = true);
}

/// The buffer's address.
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_buffer_address() -> *const u8 {
    STATE.with_borrow(|s| s.buffer.as_ptr())
}

/// Loads the snapshot in the buffer and runs it, with the arguments the
/// loader added (none, as psoup's web host does, unless it added some). A
/// checkpoint is restored into this new host and
/// continues instead (M7 design, section 3.4).
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_start() -> i32 {
    // A panic aborts (the trap the page sees says only `unreachable`), so
    // print its message and place first: a page in the field reports the
    // cause, not just the trap.
    std::panic::set_hook(Box::new(|info| {
        imports::print(format!("eurasia: VM panic: {info}").as_bytes());
        PANICKED.set(true);
    }));
    STATE.with_borrow_mut(|s| {
        let (heap, roles, machine) = match read_checkpoint(&s.buffer) {
            Ok(image) => image,
            Err(e) => return fail(s, &format!("the snapshot was refused: {e}")),
        };
        let bytes = core::mem::take(&mut s.buffer);
        let outcome = match machine {
            Some(state) => {
                // A restored session is not recorded: its replay would need
                // the host it was taken in.
                let mut vm = Vm::restore(heap, roles, state);
                vm.set_snapshot_writer(write_image);
                vm.set_jit_threshold(s.jit);
                vm.set_jit_names(s.jit_names);
                vm.set_gc_stress((s.gc_stress > 0).then_some(u64::from(s.gc_stress)));
                vm.restored_into_new_host();
                // A stopped thread that cannot go to a debugger must not run
                // on in a host whose objects it no longer has.
                if s.stop_on_start
                    && let Err(why) = vm.stop_for_debugger()
                {
                    return fail(s, &format!("the stopped thread cannot be debugged: {why}"));
                }
                let outcome = vm.continue_run(&mut WebHost);
                let outcome = trampoline(&mut vm, outcome);
                s.vm = Some(vm);
                outcome
            }
            None => {
                let owned: Vec<String> = s
                    .args
                    .iter()
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                let args: Vec<&str> = owned.iter().map(String::as_str).collect();
                let mut vm = Vm::new(heap, roles);
                vm.set_snapshot_writer(write_image);
                vm.set_gc_stress((s.gc_stress > 0).then_some(u64::from(s.gc_stress)));
                let outcome = match s.record_every {
                    Some(every) => {
                        vm.set_checkpoint_policy(every);
                        let mut log = Log {
                            checkpoint_every: every,
                            checkpoints: vec![bytes],
                            checkpoint_positions: vec![0],
                            keep_checkpoints: s.record_keep,
                            ..Log::default()
                        };
                        let outcome = record_run(&mut vm, &mut WebHost, &mut log, &args);
                        s.log = Some(log);
                        outcome
                    }
                    None => {
                        vm.set_jit_threshold(s.jit);
                        vm.set_jit_names(s.jit_names);
                        let outcome = vm.run(&mut WebHost, &args);
                        trampoline(&mut vm, outcome)
                    }
                };
                s.vm = Some(vm);
                outcome
            }
        };
        report(s, outcome)
    })
}

/// Continues a run that answered [`WAITING`].
#[unsafe(no_mangle)]
pub extern "C" fn eurasia_resume() -> i32 {
    if PANICKED.get() {
        return FAILED;
    }
    STATE.with_borrow_mut(|s| {
        let State { vm, log, .. } = s;
        let Some(vm) = vm.as_mut() else {
            return fail(s, "nothing to resume");
        };
        let outcome = match log.as_mut() {
            Some(log) => record_resume(vm, &mut WebHost, log),
            None => {
                let outcome = vm.resume(&mut WebHost);
                trampoline(vm, outcome)
            }
        };
        report(s, outcome)
    })
}

fn report(s: &mut State, outcome: Result<Completion, VmError>) -> i32 {
    match outcome {
        Ok(Completion::Returned(_)) => RETURNED,
        Ok(Completion::Exited(code)) => {
            s.exit_code = code;
            EXITED
        }
        Ok(Completion::Waiting(nanos)) => {
            s.wakeup = nanos;
            WAITING
        }
        Ok(Completion::Compiled(..)) => unreachable!("the trampoline runs compiled code"),
        Err(e) => fail(s, &format!("{e}")),
    }
}

fn fail(s: &mut State, message: &str) -> i32 {
    s.buffer = message.as_bytes().to_vec();
    FAILED
}

/// The JavaScript host. It does not block: waiting for a timer is the
/// loader's, through [`WAITING`].
struct WebHost;

impl Host for WebHost {
    fn run_compiled(&mut self, vm: &mut Vm, code: u32, block: u32) -> Option<i32> {
        // As the trampoline does.
        vm.jit_publish_constants();
        vm.jit_publish();
        let regs = vm.jit_regs();
        let status = call_compiled(code, regs, block, vm);
        adopt_frames(vm);
        adopt_arena(vm);
        Some(status)
    }

    fn print(&mut self, text: &str) {
        imports::print(text.as_bytes());
    }

    fn monotonic_nanos(&mut self) -> u64 {
        imports::monotonic_nanos() as u64
    }

    fn utc_nanos(&mut self) -> i64 {
        imports::utc_nanos() as i64
    }

    fn random_bytes(&mut self, buffer: &mut [u8]) {
        imports::random_bytes(buffer);
    }

    fn install_code(&mut self, module: &[u8]) -> Option<u32> {
        imports::install_code(module)
    }

    fn blocks(&self) -> bool {
        false
    }

    fn released(&mut self, references: &[u32]) {
        imports::release(references);
    }

    fn dropped_expats(&mut self) -> Vec<u32> {
        imports::dropped()
    }

    fn host_held(&mut self, groups: &[(Vec<u32>, Vec<u32>)]) {
        imports::host_held(groups);
    }

    fn host_operation(
        &mut self,
        op: HostOp,
        receiver: u32,
        args: &[HostValue],
        callbacks: &mut dyn HostCallbacks,
    ) -> Result<HostValue, HostError> {
        let op = match op {
            HostOp::Get => 0,
            HostOp::Set => 1,
            HostOp::Delete => 2,
            HostOp::Has => 3,
            HostOp::Call => 4,
            HostOp::Apply => 5,
            HostOp::New => 6,
            HostOp::InstanceOf => 7,
            HostOp::Bytes => 8,
        };
        if args.iter().any(|a| matches!(a, HostValue::Integer(_))) {
            return Err(HostError::Raised(String::from(
                "an integer beyond 2^53 cannot cross to JavaScript",
            )));
        }
        for a in args {
            imports::stage(a);
        }
        let callbacks: *mut (dyn HostCallbacks + '_) = callbacks;
        // SAFETY: only the lifetime is erased. The pointer is popped right
        // after the operation, before `callbacks` goes out of scope, so it
        // is never used after.
        let callbacks: *mut (dyn HostCallbacks + 'static) =
            unsafe { core::mem::transmute(callbacks) };
        CALLBACKS.with_borrow_mut(|c| c.push(callbacks));
        let tag = imports::perform(op, receiver);
        CALLBACKS.with_borrow_mut(|c| c.pop());
        match tag {
            0 => Ok(HostValue::Undefined),
            1 => Ok(HostValue::Null),
            2 => Ok(HostValue::Bool(imports::result_number() != 0.0)),
            3 => Ok(HostValue::Number(imports::result_number())),
            4 => Ok(HostValue::String(imports::result_string())),
            5 => Ok(HostValue::Ref(imports::result_number() as u32)),
            6 => Err(HostError::Raised(imports::result_string())),
            7 => Err(HostError::Dead),
            8 => Ok(HostValue::Bytes(imports::result_bytes())),
            _ => Err(HostError::Raised(String::from(
                "the host answered an unknown tag",
            ))),
        }
    }

    fn description(&self) -> &str {
        "web"
    }

    fn save_image(&mut self, name: &str, bytes: Vec<u8>) {
        imports::save_image(name.as_bytes(), &bytes);
    }

    fn deliver_image(&mut self, name: &str, bytes: &[u8]) {
        imports::deliver_image(name.as_bytes(), bytes);
    }

    fn read_file(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let ok = imports::read_file(path.as_bytes());
        let staged = imports::take_staged();
        if ok {
            Ok(staged)
        } else {
            Err(String::from_utf8_lossy(&staged).into_owned())
        }
    }

    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), String> {
        if imports::write_file(path.as_bytes(), bytes) {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&imports::take_staged()).into_owned())
        }
    }
}

/// The host imports, on wasm32; elsewhere (the crate's own tests) inert
/// stand-ins.
#[cfg(target_arch = "wasm32")]
mod imports {
    #[link(wasm_import_module = "eurasia")]
    unsafe extern "C" {
        #[link_name = "print"]
        fn host_print(ptr: *const u8, len: usize);
        #[link_name = "monotonic_nanos"]
        fn host_monotonic_nanos() -> f64;
        #[link_name = "utc_nanos"]
        fn host_utc_nanos() -> f64;
        #[link_name = "read_file"]
        fn host_read_file(path: *const u8, path_len: usize) -> i32;
        #[link_name = "write_file"]
        fn host_write_file(path: *const u8, path_len: usize, ptr: *const u8, len: usize) -> i32;
        #[link_name = "staged_length"]
        fn host_staged_length() -> usize;
        #[link_name = "staged_copy"]
        fn host_staged_copy(ptr: *mut u8);
        #[link_name = "random_bytes"]
        fn host_random_bytes(ptr: *mut u8, len: usize);
        #[link_name = "save_image"]
        fn host_save_image(name: *const u8, name_len: usize, ptr: *const u8, len: usize);
        #[link_name = "deliver_image"]
        fn host_deliver_image(name: *const u8, name_len: usize, ptr: *const u8, len: usize);
        #[link_name = "install_code"]
        fn host_install_code(ptr: *const u8, len: usize) -> i32;
        fn ffi_arg_undefined();
        fn ffi_arg_null();
        fn ffi_arg_bool(b: i32);
        fn ffi_arg_number(x: f64);
        fn ffi_arg_string(ptr: *const u8, len: usize);
        fn ffi_arg_ref(r: u32);
        fn ffi_arg_expat(e: u32);
        fn ffi_arg_bytes(ptr: *const u8, len: usize);
        fn cb_arg_count() -> u32;
        fn cb_arg(i: u32) -> i32;
        fn ffi_perform(op: i32, receiver: u32) -> i32;
        fn ffi_release(ptr: *const u32, len: usize);
        fn ffi_next_dropped() -> i32;
        fn ffi_host_held(ptr: *const u32, len: usize);
        fn ffi_result_number() -> f64;
        fn ffi_result_string_length() -> usize;
        fn ffi_result_string_copy(ptr: *mut u8);
    }

    use eurasia_core::host::HostValue;

    /// Stages one argument of the next operation.
    pub fn stage(v: &HostValue) {
        // SAFETY: plain values; for a string the host reads `len` bytes at
        // `ptr` during the call.
        unsafe {
            match v {
                HostValue::Undefined => ffi_arg_undefined(),
                HostValue::Null => ffi_arg_null(),
                HostValue::Bool(b) => ffi_arg_bool(i32::from(*b)),
                HostValue::Number(x) => ffi_arg_number(*x),
                HostValue::String(s) => ffi_arg_string(s.as_ptr(), s.len()),
                HostValue::Ref(r) => ffi_arg_ref(*r),
                HostValue::Expat(e) => ffi_arg_expat(*e),
                HostValue::Bytes(b) => ffi_arg_bytes(b.as_ptr(), b.len()),
                // Refused before staging (Host::host_operation).
                HostValue::Integer(n) => ffi_arg_number(*n as f64),
            }
        }
    }

    /// The arguments of the host's call of an expat.
    pub fn callback_arguments() -> Vec<HostValue> {
        // SAFETY: plain values; each cb_arg makes that argument the result.
        unsafe {
            (0..cb_arg_count())
                .map(|i| match cb_arg(i) {
                    1 => HostValue::Null,
                    2 => HostValue::Bool(ffi_result_number() != 0.0),
                    3 => HostValue::Number(ffi_result_number()),
                    4 => HostValue::String(result_string()),
                    5 => HostValue::Ref(ffi_result_number() as u32),
                    _ => HostValue::Undefined,
                })
                .collect()
        }
    }

    /// Lets the host go of the objects `references` name ([`Host::released`]).
    pub fn release(references: &[u32]) {
        // SAFETY: the host reads `len` numbers at `ptr` during the call.
        unsafe { ffi_release(references.as_ptr(), references.len()) }
    }

    /// Tells the host which expats only it holds, and the references only
    /// they reach ([`Host::host_held`]), as one run of numbers: for each
    /// group, its expats' count and numbers, then its references' count
    /// and numbers.
    pub fn host_held(groups: &[(Vec<u32>, Vec<u32>)]) {
        let mut words = Vec::new();
        for (expats, references) in groups {
            words.push(expats.len() as u32);
            words.extend_from_slice(expats);
            words.push(references.len() as u32);
            words.extend_from_slice(references);
        }
        // SAFETY: the host reads `len` numbers at `ptr` during the call.
        unsafe { ffi_host_held(words.as_ptr(), words.len()) }
    }

    /// The expats whose wrappers the host's collector freed since it was
    /// last asked ([`Host::dropped_expats`]).
    pub fn dropped() -> Vec<u32> {
        // SAFETY: plain values.
        core::iter::from_fn(|| u32::try_from(unsafe { ffi_next_dropped() }).ok()).collect()
    }

    /// Performs operation `op` on the object `receiver` refers to, with the
    /// staged arguments; answers the result's tag.
    pub fn perform(op: i32, receiver: u32) -> i32 {
        // SAFETY: plain values.
        unsafe { ffi_perform(op, receiver) }
    }

    /// The result, when it is a number, Boolean or reference.
    pub fn result_number() -> f64 {
        // SAFETY: no arguments.
        unsafe { ffi_result_number() }
    }

    /// The result, when it is a string (or an exception's description).
    pub fn result_string() -> String {
        String::from_utf8(result_bytes()).unwrap_or_default()
    }

    /// The result's bytes: a string's UTF-8, or the bytes of
    /// [`HostOp::Bytes`](eurasia_core::host::HostOp::Bytes).
    pub fn result_bytes() -> Vec<u8> {
        // SAFETY: the host writes exactly ffi_result_string_length() bytes
        // into the buffer.
        unsafe {
            let mut buffer = vec![0u8; ffi_result_string_length()];
            ffi_result_string_copy(buffer.as_mut_ptr());
            buffer
        }
    }

    pub fn print(bytes: &[u8]) {
        // SAFETY: the host reads `len` bytes at `ptr` during the call.
        unsafe { host_print(bytes.as_ptr(), bytes.len()) }
    }

    pub fn monotonic_nanos() -> f64 {
        // SAFETY: no arguments; the host answers a number.
        unsafe { host_monotonic_nanos() }
    }

    pub fn utc_nanos() -> f64 {
        // SAFETY: as above.
        unsafe { host_utc_nanos() }
    }

    pub fn random_bytes(buffer: &mut [u8]) {
        // SAFETY: the host writes at most `len` bytes at `ptr` during the call.
        unsafe { host_random_bytes(buffer.as_mut_ptr(), buffer.len()) }
    }

    pub fn save_image(name: &[u8], bytes: &[u8]) {
        // SAFETY: the host reads both byte ranges during the call.
        unsafe { host_save_image(name.as_ptr(), name.len(), bytes.as_ptr(), bytes.len()) }
    }

    pub fn deliver_image(name: &[u8], bytes: &[u8]) {
        // SAFETY: the host reads both byte ranges during the call.
        unsafe { host_deliver_image(name.as_ptr(), name.len(), bytes.as_ptr(), bytes.len()) }
    }

    /// Reads the file `path` (a host with files: Node): whether it could,
    /// the contents or the reason staged ([`take_staged`]).
    pub fn read_file(path: &[u8]) -> bool {
        // SAFETY: the host reads the path during the call.
        unsafe { host_read_file(path.as_ptr(), path.len()) == 0 }
    }

    /// Writes `bytes` to the file `path`: whether it could (if not, the
    /// reason staged).
    pub fn write_file(path: &[u8], bytes: &[u8]) -> bool {
        // SAFETY: the host reads both byte ranges during the call.
        unsafe { host_write_file(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len()) == 0 }
    }

    /// The bytes the host staged (a file's contents, or a reason).
    pub fn take_staged() -> Vec<u8> {
        // SAFETY: the host writes exactly the staged length at the pointer.
        unsafe {
            let mut v = vec![0; host_staged_length()];
            host_staged_copy(v.as_mut_ptr());
            v
        }
    }

    /// Compiles and instantiates a module, puts its function in this
    /// module's function table, and answers its index.
    pub fn install_code(module: &[u8]) -> Option<u32> {
        // SAFETY: the host reads the bytes during the call.
        let i = unsafe { host_install_code(module.as_ptr(), module.len()) };
        u32::try_from(i).ok()
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod imports {
    pub fn print(bytes: &[u8]) {
        let _ = bytes;
    }

    pub fn monotonic_nanos() -> f64 {
        0.0
    }

    pub fn utc_nanos() -> f64 {
        0.0
    }

    pub fn random_bytes(buffer: &mut [u8]) {
        buffer.fill(0);
    }

    pub fn save_image(name: &[u8], bytes: &[u8]) {
        let _ = (name, bytes);
    }

    pub fn deliver_image(name: &[u8], bytes: &[u8]) {
        let _ = (name, bytes);
    }

    pub fn read_file(path: &[u8]) -> bool {
        let _ = path;
        false
    }

    pub fn write_file(path: &[u8], bytes: &[u8]) -> bool {
        let _ = (path, bytes);
        false
    }

    pub fn take_staged() -> Vec<u8> {
        b"this host has no files".to_vec()
    }

    pub fn install_code(module: &[u8]) -> Option<u32> {
        let _ = module;
        None
    }

    pub fn stage(v: &eurasia_core::host::HostValue) {
        let _ = v;
    }

    pub fn callback_arguments() -> Vec<eurasia_core::host::HostValue> {
        Vec::new()
    }

    /// Without a JavaScript host there is nothing to let go of.
    pub fn release(references: &[u32]) {
        let _ = references;
    }

    /// Without a JavaScript host nothing is dropped.
    pub fn dropped() -> Vec<u32> {
        Vec::new()
    }

    /// Without a JavaScript host nothing is held weakly.
    pub fn host_held(groups: &[(Vec<u32>, Vec<u32>)]) {
        let _ = groups;
    }

    /// Without a JavaScript host every operation raises.
    pub fn perform(op: i32, receiver: u32) -> i32 {
        let _ = (op, receiver);
        6
    }

    pub fn result_number() -> f64 {
        0.0
    }

    pub fn result_string() -> String {
        String::from("no JavaScript host")
    }

    pub fn result_bytes() -> Vec<u8> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_report_the_core_versions() {
        assert_eq!(eurasia_kernel_version(), u32::from(KERNEL_VERSION));
        assert_eq!(eurasia_bytecode_version(), u32::from(BYTECODE_VERSION));
        assert_eq!(eurasia_snapshot_format_version(), u32::from(FORMAT_VERSION));
    }

    #[test]
    fn a_refused_snapshot_reports_why() {
        let buffer = eurasia_buffer(3);
        // SAFETY: the buffer has three bytes.
        unsafe { buffer.copy_from_nonoverlapping(b"bad".as_ptr(), 3) };
        assert_eq!(eurasia_start(), FAILED);
        // SAFETY: the error is eurasia_buffer_length() bytes at eurasia_error().
        let message =
            unsafe { std::slice::from_raw_parts(eurasia_error(), eurasia_buffer_length()) };
        assert!(
            std::str::from_utf8(message)
                .unwrap()
                .starts_with("the snapshot was refused")
        );
    }
}
