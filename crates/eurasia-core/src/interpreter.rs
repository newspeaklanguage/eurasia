// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.

//! The V5 interpreter.
//!
//! Frames live on a Rust-managed stack (implementation plan, section 2.4).
//! The operand stack holds, for each frame, the message receiver, then the
//! arguments, then the locals, then the frame's operands.
//!
//! Send lookup follows psoup exactly (`interpreter.cc`: `OrdinarySendMiss`,
//! `LexicalSend`, `ProtectedSend`, `ImplicitReceiverSendMiss`,
//! `OuterSendMiss`, `SuperSendMiss`, `DNUSend`), which is also the lookup of
//! the formal semantics.
//!
//! M1 scope: sends, lookup, DNU, natives with their three outcomes, the
//! failure path, local returns, branches, literals, parameters, locals and
//! arrays. Closures, non-local return, eventual sends and
//! `nonBooleanReceiver:` arrive in M2 and are reported as unimplemented.

// Errors are built lazily (`ok_or_else`) on the hot paths: building one
// eagerly and dropping it cost about a fifth of the run time
// (EURASIA_PERFORMANCE_2026-11-19.md).
#![allow(clippy::unnecessary_lazy_evaluations)]

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::bytecode::{SendKind, instruction_length, op};
use crate::gc;
use crate::host::{Clock, Host};
use crate::host::{HostCallbacks, HostError, HostValue};
use crate::machine::{ActorState, FrameState, MachineState};
use crate::natives::{self, Native, NativeContext, Outcome, Reason};
use crate::object::{
    Access, Body, FROZEN, Format, Heap, MethodHeader, MethodKind, PromiseRecord, SHARED, Space,
    VALUE, VALUE_CLASS,
};
use crate::roles::{Role, Roles};
use crate::value::Value;

/// The deepest frame stack M1 allows. Exceeding it is an error in M1; in M2
/// it becomes the failure `#exhausted: #stack` (operation list, section 0).
pub const MAX_FRAMES: usize = 100_000;

/// Why execution stopped abnormally. These are VM-level errors, not Newspeak
/// exceptions: a correct image never causes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmError {
    /// A value that should be an object of some kind is not.
    Malformed(&'static str),
    /// Bytecode that does not decode, or an operand out of range.
    InvalidBytecode {
        /// The method's selector.
        selector: String,
        /// The zero-based bytecode index.
        index: usize,
    },
    /// An instruction or feature that a later milestone implements.
    Unimplemented {
        /// What is missing.
        what: &'static str,
        /// The method's selector.
        selector: String,
    },
    /// A method's class chain does not contain the mixin it was compiled in.
    MixinApplicationNotFound,
    /// No `doesNotUnderstand:` method anywhere in the class chain.
    RecursiveDoesNotUnderstand,
    /// A method header names an unknown native, or the wrong arity.
    BadNative(u32),
    /// The frame stack exceeded [`MAX_FRAMES`]; the innermost frames and
    /// the outermost few, innermost first, as `Class>>selector` (the
    /// receiver's class).
    StackExhausted(Vec<String>),
    /// A getter or setter ran on an object without that slot.
    BadSlotAccess {
        /// The accessor's selector.
        selector: String,
        /// The receiver's class name, if it has one.
        receiver_class: String,
    },
    /// The step limit set by [`Vm::set_step_limit`] was reached.
    StepLimitReached,
    /// The image has no method for a VM upcall (named by its role).
    MissingUpcall(&'static str),
    /// The host asked the VM to stop ([`Host::interrupted`]): a replay that
    /// diverged.
    Interrupted,
    /// The live objects came near the arena's word limit
    /// ([`crate::Heap::word_limit`]) and a full collection did not free
    /// enough: the VM stops rather than exhaust the host's memory. It
    /// stays stopped: every later run or callback fails the same way.
    OutOfMemory {
        /// The words live after the collection.
        live: usize,
        /// The word limit.
        limit: usize,
    },
    /// A replay reached its stop ([`Vm::set_stop_rule`]); the moment is
    /// [`Vm::take_stopped`]'s.
    Stopped,
}

/// Where a replay stops (time travel, tier 2; newspeak's
/// `EURASIA_TIME_TRAVEL_DESIGN_2026-11-30.md`, section 7):
/// [`Vm::set_stop_rule`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StopRule {
    /// Count the activations of methods with this selector (hits), where a
    /// stop may fall.
    pub selector: Option<String>,
    /// Stop at the hit with this number (from 1); 0: only count them.
    pub hit: u64,
    /// Stop at the first safepoint, where a stop may fall, at which the
    /// allocation counter has reached this.
    pub at_allocation: Option<u64>,
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VmError::Malformed(what) => write!(f, "malformed image: {what}"),
            VmError::InvalidBytecode { selector, index } => {
                write!(f, "invalid bytecode in {selector} at index {index}")
            }
            VmError::Unimplemented { what, selector } => {
                write!(f, "{what} is not implemented yet (in {selector})")
            }
            VmError::MixinApplicationNotFound => write!(f, "cannot find mixin application"),
            VmError::RecursiveDoesNotUnderstand => write!(f, "recursive #doesNotUnderstand:"),
            VmError::BadNative(id) => write!(f, "bad native method (catalog id {id})"),
            VmError::StackExhausted(top) => {
                write!(f, "stack exhausted; innermost frames: {}", top.join(" < "))
            }
            VmError::BadSlotAccess {
                selector,
                receiver_class,
            } => write!(
                f,
                "accessor {selector} on an instance of {receiver_class}, which has no such slot"
            ),
            VmError::StepLimitReached => write!(f, "step limit reached"),
            VmError::MissingUpcall(role) => write!(f, "the image has no method for {role}"),
            VmError::Interrupted => write!(f, "interrupted by the host"),
            VmError::OutOfMemory { live, limit } => write!(
                f,
                "out of memory: {live} words live after a full collection, of a limit of {limit}"
            ),
            VmError::Stopped => write!(f, "stopped at the replay's stop"),
        }
    }
}

/// How a run ended normally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completion {
    /// The entry send returned this value.
    Returned(Value),
    /// The program sent `vm exit:` with this code.
    Exited(i32),
    /// Nothing can run before this monotonic time (in nanoseconds), the next
    /// timer, and the host does not block ([`Host::blocks`]): it calls
    /// [`Vm::resume`] once that time has come.
    Waiting(u64),
    /// The top frame is at an entry of a compiled method: the host calls
    /// compiled function `.0` with the VM's address and the entry's block
    /// `.1`, then [`Vm::continue_after_compiled`] with its status
    /// (newspeak/EURASIA_COMPILER_DESIGN_2026-11-19.md).
    Compiled(u32, u32),
}

/// A frame: a plain record of integers (every bit pattern is one), which
/// compiled code can also push and pop: its layout is fixed (`#[repr(C)]`;
/// on wasm32, `crate::compiler`'s `FRAME_` offsets, checked below).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Frame {
    /// A number unique to this frame for the life of the VM.
    serial: u64,
    method: Value,
    /// The method's literal array and mixin, so that a send does not look
    /// the method up; reloaded whenever the lookup cache is cleared.
    literals: Value,
    mixin: Value,
    receiver: Value,
    /// The frame's activation handle, once something has asked for it.
    activation: OptValue,
    /// For a closure frame, the closure.
    closure: OptValue,
    /// The frame's bytecode: 0, its method's; else `k`, the VM's pinned
    /// code `k - 1`. A method's bytecode can change only while it is
    /// unfrozen (`Method>>bytecode:`); a frame keeps the code it began
    /// with, pinned when its method's is replaced.
    code: u32,
    /// Index of the message receiver; the arguments follow it.
    bp: usize,
    arg_count: usize,
    /// Index of the first local.
    lp: usize,
    ip: usize,
}

#[cfg(target_pointer_width = "32")]
const _: () = {
    use crate::compiler as c;
    use core::mem::{offset_of, size_of};
    assert!(size_of::<Frame>() == c::FRAME_SIZE as usize);
    assert!(offset_of!(Frame, serial) == c::FRAME_SERIAL as usize);
    assert!(offset_of!(Frame, method) == c::FRAME_METHOD as usize);
    assert!(offset_of!(Frame, literals) == c::FRAME_LITERALS as usize);
    assert!(offset_of!(Frame, mixin) == c::FRAME_MIXIN as usize);
    assert!(offset_of!(Frame, receiver) == c::FRAME_RECEIVER as usize);
    assert!(offset_of!(Frame, activation) == c::FRAME_ACTIVATION as usize);
    assert!(offset_of!(Frame, closure) == c::FRAME_CLOSURE as usize);
    assert!(offset_of!(Frame, code) == c::FRAME_CODE as usize);
    assert!(offset_of!(Frame, bp) == c::FRAME_BP as usize);
    assert!(offset_of!(Frame, arg_count) == c::FRAME_ARG_COUNT as usize);
    assert!(offset_of!(Frame, lp) == c::FRAME_LP as usize);
    assert!(offset_of!(Frame, ip) == c::FRAME_IP as usize);
    assert!(size_of::<TargetEntry>() == c::TARGET_SIZE as usize);
    assert!(offset_of!(TargetEntry, method) == c::TARGET_METHOD as usize);
    assert!(offset_of!(TargetEntry, literals) == c::TARGET_LITERALS as usize);
    assert!(offset_of!(TargetEntry, mixin) == c::TARGET_MIXIN as usize);
    assert!(offset_of!(TargetEntry, fixed) == c::TARGET_FIXED as usize);
    assert!(offset_of!(TargetEntry, function) == c::TARGET_FUNCTION as usize);
    assert!(offset_of!(TargetEntry, literal_offset) == c::TARGET_LITERAL_OFFSET as usize);
    assert!(offset_of!(TargetEntry, literal_count) == c::TARGET_LITERAL_COUNT as usize);
    assert!(offset_of!(TargetEntry, locals) == c::TARGET_LOCALS as usize);
    assert!(offset_of!(TargetEntry, receiver_kind) == c::TARGET_RECEIVER_KIND as usize);
    assert!(size_of::<ClosureTarget>() == c::CTARGET_SIZE as usize);
    assert!(offset_of!(ClosureTarget, method) == c::CTARGET_METHOD as usize);
    assert!(offset_of!(ClosureTarget, literals) == c::CTARGET_LITERALS as usize);
    assert!(offset_of!(ClosureTarget, mixin) == c::CTARGET_MIXIN as usize);
    assert!(offset_of!(ClosureTarget, initial_ip) == c::CTARGET_INITIAL_IP as usize);
    assert!(offset_of!(ClosureTarget, function) == c::CTARGET_FUNCTION as usize);
    assert!(offset_of!(ClosureTarget, block) == c::CTARGET_BLOCK as usize);
    assert!(offset_of!(ClosureTarget, literal_offset) == c::CTARGET_LITERAL_OFFSET as usize);
    assert!(offset_of!(ClosureTarget, literal_count) == c::CTARGET_LITERAL_COUNT as usize);
    assert!(offset_of!(ClosureTarget, args) == c::CTARGET_ARGS as usize);
};

/// An optional Value in one word: 0 (SmallInteger 0, never an activation
/// or a closure) is none.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OptValue(u64);

impl OptValue {
    const NONE: OptValue = OptValue(0);
    fn get(self) -> Option<Value> {
        (self.0 != 0).then(|| Value::from_bits(self.0))
    }
    fn is_some(self) -> bool {
        self.0 != 0
    }
    fn map(self, f: impl FnOnce(Value) -> Value) -> OptValue {
        self.get().map(f).into()
    }
    fn unwrap_or(self, v: Value) -> Value {
        self.get().unwrap_or(v)
    }
    fn expect(self, why: &str) -> Value {
        self.get().expect(why)
    }
}

impl From<Option<Value>> for OptValue {
    fn from(v: Option<Value>) -> OptValue {
        v.map_or(OptValue::NONE, |v| OptValue(v.to_bits()))
    }
}

impl IntoIterator for OptValue {
    type Item = Value;
    type IntoIter = core::option::IntoIter<Value>;
    fn into_iter(self) -> Self::IntoIter {
        self.get().into_iter()
    }
}

enum Step {
    Continue,
    Done(Completion),
}

/// How a send looks its method up: the key of the lookup cache besides the
/// receiver's class and the selector (and, for every rule but `Ordinary`,
/// the sending method's mixin).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Ordinary,
    SelfSend,
    Super,
    ImplicitReceiver,
    /// An outer send this many levels out.
    Outer(usize),
}

impl Rule {
    fn code(self) -> u64 {
        match self {
            Rule::Ordinary => 0,
            Rule::SelfSend => 1,
            Rule::Super => 2,
            Rule::ImplicitReceiver => 3,
            Rule::Outer(depth) => 4 + depth as u64,
        }
    }
}

/// Where a send's receiver comes from, once its method is found.
#[derive(Clone, Copy, Debug)]
enum TargetReceiver {
    /// Already on the stack, below the arguments (an ordinary send).
    Present,
    /// The sending frame's receiver, inserted below the arguments.
    Frame,
    /// An enclosing object, inserted below the arguments; it depends only on
    /// the receiver's class and the sending mixin, so it can be cached.
    Fixed(Value),
}

/// What a send runs: the method and its header (so that activating an
/// accessor or a native does not look the method up), its receiver and,
/// for an accessor, the absolute index of its slot in that receiver.
#[derive(Clone, Copy, Debug)]
struct Target {
    method: Value,
    header: MethodHeader,
    receiver: TargetReceiver,
    slot: Option<usize>,
}

/// An entry of the lookup cache: a send's key and what it runs. An
/// ordinary send that finds no method is cached too (`dnu`): its target is
/// the #doesNotUnderstand: method the receiver's class answers, which the
/// send runs with the message, unless `alien` says what that method would
/// do. (Every change to the program flushes the cache, so a method added
/// later is found.)
#[derive(Clone, Copy, Debug)]
struct CacheEntry {
    class: Value,
    selector: Value,
    mixin: Value,
    rule: Rule,
    target: Target,
    dnu: bool,
    alien: AlienSend,
}

/// What `Alien>>doesNotUnderstand:` (the kernel's) does with a message,
/// decided once per selector for a send the lookup cache holds: the host
/// call `perform: name withArguments: arguments` (`Call`: the name, the
/// selector's first keyword; the target, the `perform:withArguments:`
/// method), or `false` (`isKindOf…`, no arguments). `None`: the method
/// itself runs (`isDead`, `new`, any other class). `Unasked`: the method
/// runs, and the send is not cached, because the kernel has not yet asked
/// the host how it names methods; once it has, the decision is made for
/// good. So which way a send goes depends only on the program's state,
/// never on what the cache holds or evicts: the two ways allocate
/// differently, and the allocation clock is part of the contract (Eastasia
/// design, section 3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlienSend {
    None,
    Call(Value),
    False,
    Unasked,
}

/// A compiled method that compiled code's inline caches enter directly
/// ([`Vm::compiled_call`]): what activating it needs, looked up once per
/// lookup-cache epoch.
///
/// Compiled code reads the table too, to push a target's frame itself: its
/// layout is fixed (`#[repr(C)]`; `crate::compiler`'s `TARGET_` offsets).
#[repr(C)]
#[derive(Clone, Copy)]
struct TargetEntry {
    method: Value,
    literals: Value,
    mixin: Value,
    /// A [`TargetReceiver::Fixed`] receiver (else 0).
    fixed: Value,
    function: u32,
    /// The literals' first element, in bytes from the arena's start, and
    /// how many there are.
    literal_offset: u32,
    literal_count: u32,
    locals: u32,
    args: u32,
    /// The [`TargetReceiver`]: 0 present, 1 the frame's, 2 fixed.
    receiver_kind: u32,
}

impl TargetEntry {
    fn receiver(&self) -> TargetReceiver {
        match self.receiver_kind {
            0 => TargetReceiver::Present,
            1 => TargetReceiver::Frame,
            _ => TargetReceiver::Fixed(self.fixed),
        }
    }
}

/// A closure body that compiled code's closure inline caches enter
/// directly: closures of `method` whose body starts at `initial_ip` (a
/// SmallInteger) and take `args` arguments. Compiled code reads the table:
/// its layout is fixed (`crate::compiler`'s `CTARGET_` offsets).
#[repr(C)]
#[derive(Clone, Copy)]
struct ClosureTarget {
    method: Value,
    literals: Value,
    mixin: Value,
    initial_ip: Value,
    function: u32,
    block: u32,
    /// As in [`TargetEntry`].
    literal_offset: u32,
    literal_count: u32,
    args: u32,
}

/// Inline-cache targets per lookup-cache epoch, at most.
const MAX_JIT_TARGETS: usize = 1 << 14;

/// How [`Vm::run_simple`]'s inner loop ends.
enum Exit {
    /// At the instruction where the event loop polls the host.
    Polls,
    /// At an instruction for `step`.
    Step,
    /// After a send it made itself.
    Sent(Option<Completion>),
    /// At a loop head where compiled code can take the frame over (a
    /// backward jump compiled its method, or found it compiled).
    Entry,
}

/// The common selectors (0 to 13: `+` to `=`) with SmallInteger fast paths.
const SMALL_INTEGER_FAST_PATHS: usize = 14;

/// The lookup cache's size, a power of two. It is direct-mapped, and its
/// index hashes addresses, so which hot sends collide depends on where
/// objects sit in the image: at 4096 entries an unrelated change to the
/// image moved DeltaBlue and ParserCombinators by about 10%; at 8192 the
/// conflicts are rare enough that they no longer showed. (A 2-way cache of
/// 4096 was steady but 15% slower: the second compare costs more than the
/// misses do.)
const LOOKUP_CACHE_SIZE: usize = 8192;

/// The lookup cache slot of a key.
fn cache_index(class: Value, selector: Value, mixin: Value, rule: Rule) -> usize {
    let h =
        (class.to_bits() ^ selector.to_bits().rotate_left(21) ^ mixin.to_bits().rotate_left(42))
            .wrapping_add(rule.code())
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> (64 - LOOKUP_CACHE_SIZE.trailing_zeros())) as usize
}

/// A VM: a heap, its roles, and the execution state of its one actor (M1).
pub struct Vm {
    /// The heap.
    pub heap: Heap,
    /// The roles.
    pub roles: Roles,
    stack: Vec<Value>,
    frames: Vec<Frame>,
    /// Code a frame keeps after its method's bytecode was replaced
    /// ([`Frame::code`] `k` is `pinned_codes[k - 1]`).
    pinned_codes: Vec<Rc<[u8]>>,
    /// The code of a frame whose method is not a method (none).
    no_code: Rc<[u8]>,
    symbols: BTreeMap<&'static str, Value>,
    step_limit: Option<u64>,
    snapshot_writer: Option<SnapshotWriter>,
    /// The allocation counter after the last collection.
    gc_counter: u64,
    /// Allocations after which the next safepoint collects.
    gc_budget: u64,
    /// Stress testing: collect after this many allocations, whatever the
    /// live size.
    gc_stress: Option<u64>,
    /// Collections so far.
    collections: u64,
    /// Set when a turn ends with `finish:`: the next timer's time (0: none).
    finished_turn: Option<u64>,
    /// Whether the image runs a message loop (the MessageLoop role is set).
    has_loop: bool,
    /// The cohort's actors (`EURASIA_ACTORS_DESIGN_2026-11-17.md` section
    /// 5); actor 0 runs the image's own platform.
    actors: Vec<Actor>,
    /// The running actor.
    current: usize,
    /// Expats (operation list, section 10): objects the host holds by
    /// reference (today closures, which it may call), with their owning
    /// actors; a host function names one by its index. A released expat
    /// (`vm releaseExpat:`) is a tombstone, nil owned by [`RELEASED_EXPAT`],
    /// and its number is never reused while the host may still name it
    /// (`EURASIA_EXPAT_LIFETIME_DESIGN_2026-12-02.md`, section 3). One the
    /// host dropped ([`Host::dropped_expats`], section 4) is free, nil owned
    /// by [`FREE_EXPAT`], and its number is given out again.
    expats: Vec<(Value, u32)>,
    /// The receivers, arguments and fixed answers of host calls under way,
    /// nested: roots while the host runs, since the interpreter has taken
    /// them off the stack and a callback may collect (Eastasia's in-flight
    /// roots). Empty between host calls.
    in_flight: Vec<Value>,
    /// The free expat numbers, lowest first, rebuilt with the index.
    free_expats: BTreeSet<u32>,
    /// Whether the host was last told of host-held groups
    /// ([`Host::host_held`]; expat lifetime design, section 5), and so may
    /// hold some references weakly.
    host_held_reported: bool,
    /// The last report's host-held expats, groups and references, for
    /// measuring ([`Vm::host_held_counts`]).
    host_held_counts: (usize, usize, usize, u64),
    /// [`Vm::host_share`] after the last full clearing point.
    host_share_at_full: usize,
    /// Each live expat's number, by its object (bits) and owner, so that an
    /// object crossing again crosses as the same expat (section 3.2).
    /// Rebuilt whenever objects move ([`Vm::rebuild_expat_index`]).
    expat_index: BTreeMap<(u64, u32), u32>,
    /// Callbacks now running, nested.
    callback_depth: usize,
    /// The VM ran out of memory ([`VmError::OutOfMemory`]), and stays
    /// stopped.
    exhausted: Option<VmError>,
    /// The host references this VM was handed (every [`HostValue::Ref`]
    /// it made an Alien of, but the host's undefined and global objects)
    /// and has not yet released ([`Host::released`]). Not part of an image:
    /// a restore into a new host kills its Aliens, and a VM restored
    /// otherwise (a replay's) releases only what it was handed since.
    host_references: BTreeSet<u32>,
    /// The code the program exited with (`vm exit:`) within a callback. The
    /// callback cannot answer the run's completion, for the host called it:
    /// it answers the host `undefined`, as every callback after it does
    /// without running, and the run is over when the VM is next asked to go
    /// on, or, for a callback within a turn, when the host operation that
    /// made it returns (as Eastasia does).
    exited: Option<i32>,
    /// Whether the innermost callback runs with no turn under it (see
    /// [`Vm::run_callback_frames`]).
    callback_idle: bool,
    /// Time travel, tier 2: the stop a replay watches for, the allocation
    /// counts at the rule's selector's hits so far, and the moment once it
    /// stopped ([`Vm::set_stop_rule`]).
    stop_rule: Option<alloc::boxed::Box<StopRule>>,
    /// Restored from a moment taken in an idle callback: the bottom frame
    /// is the callback boundary, whose return ends it (see the event loop).
    restored_in_idle_callback: bool,
    stop_hits: Vec<u64>,
    stopped: Option<Vec<u8>>,
    /// Commits so far (`vm programVersion`).
    program_version: u64,
    /// The checkpoint policy (`vm checkpointPolicy:`): a checkpoint at the
    /// first safepoint after this many allocations; 0 is none.
    checkpoint_every: u64,
    /// The allocation counter at the last checkpoint.
    last_checkpoint: u64,
    /// `vm checkpointNow` asked for one at the next safepoint.
    checkpoint_pending: bool,
    /// `saveImage:` asked for the checkpoint at the next safepoint to be
    /// saved under this name.
    save_pending: Option<String>,
    /// Steps until the event loop next asks the host whether to stop.
    interrupt_countdown: u32,
    /// The allocation count at which the next collection or checkpoint can
    /// be due, so that a safepoint costs one comparison until then. Any
    /// change to what decides that sets it to 0, which makes the next
    /// safepoint check in full and compute it again.
    safepoint_at: u64,
    /// Restored into a new host: the next [`Vm::continue_run`] begins a new
    /// incarnation.
    incarnation_pending: bool,
    /// The program's clock: the host's, shifted after a restore into a new
    /// host so that time goes on ([`Clock`]).
    clock: Clock,
    /// The global lookup cache. It holds references, so it is cleared
    /// whenever objects move or are forwarded (a collection, a commit) and
    /// whenever a method or mixin is written; like psoup's, it is not
    /// cleared when an element of a mixin's (unfrozen) method array is.
    lookup_cache: Vec<Option<CacheEntry>>,
    /// Activations of a method before it is compiled; 0: never.
    jit_threshold: i64,
    /// See [`Vm::set_jit_names`].
    jit_names: bool,
    /// What compiled code stopped the run with ([`crate::compiler::STOP`]).
    jit_stop: Option<Result<Option<Completion>, VmError>>,
    /// The frame count when the host last entered compiled code: compiled
    /// callees nest in the host's own stack, so their depth is bounded.
    jit_base: usize,
    /// The registers compiled code reads ([`crate::compiler::Regs`]), boxed
    /// so that their address holds while it runs.
    jit_regs: alloc::boxed::Box<crate::compiler::Regs>,
    /// The targets of compiled code's method inline caches, by index;
    /// cleared with the lookup cache, whose epoch the caches check.
    jit_targets: Vec<TargetEntry>,
    /// Each target's index, by its method and receiver.
    jit_target_index: alloc::collections::BTreeMap<(u64, u64), u32>,
    /// The targets of compiled code's closure inline caches, by index, and
    /// each one's index by its method and body; cleared with the lookup
    /// cache.
    jit_closure_targets: Vec<ClosureTarget>,
    jit_closure_target_index: alloc::collections::BTreeMap<(u64, u32), u32>,
    /// For each arithmetic or comparison common selector (0 to 13), whether
    /// SmallInteger's method for it is the native the fast path computes:
    /// 0 not yet known, 1 yes, 2 no. Cleared with the lookup cache.
    small_integer_fast: [u8; SMALL_INTEGER_FAST_PATHS],
}

/// Which collection [`Vm::collect`] runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Collection {
    /// The nursery only.
    Minor,
    /// Everything, clearing weak references to garbage.
    Full,
    /// Everything not reachable at all, weakly or strongly (a checkpoint's).
    KeepingWeak,
}

/// A VM actor: its message loop (in its platform), its mailbox of packets
/// (Arrays in its heap), and its next timer. Its heap is the objects of
/// space `Actor(n)`. Turns run to completion, so an actor that is not
/// running has no stack (until pausing, M6).
struct Actor {
    message_loop: Value,
    mailbox: VecDeque<Value>,
    /// The monotonic time of its next timer, in nanoseconds; 0: none.
    wakeup: u64,
    /// A callback ran while the VM was idle: its message loop must run (to
    /// drain the sends the callback queued) even with no packet or timer.
    poked: bool,
}

/// How deeply callbacks may nest (design doc section 4; psoup's limit).
const MAX_CALLBACK_NESTING: usize = 64;

/// The fewest allocations between scheduled collections.
const MIN_GC_BUDGET: u64 = 1 << 20;

/// Below this many host references and live expats, their growth alone
/// never makes a full clearing point due ([`Vm::host_share`]).
const MIN_HOST_SHARE: usize = 4096;

/// Serializes a heap and its roles (the snapshot format's writer). The core
/// cannot depend on `eurasia-snapshot`, which depends on it, so the embedder
/// supplies the writer; `vm snapshot` fails with `unsupported` without one.
/// Given a machine state, it writes a checkpoint (M7), which a VM restores
/// to continue where it was taken; without one, a snapshot to start afresh.
pub type SnapshotWriter = fn(&Heap, &Roles, Option<&MachineState>) -> Vec<u8>;

/// How often the event loop asks the host whether to stop.
const INTERRUPT_INTERVAL: u32 = 1024;

impl Vm {
    /// A VM over a loaded heap.
    pub fn new(heap: Heap, roles: Roles) -> Vm {
        Vm {
            heap,
            roles,
            stack: Vec::new(),
            frames: Vec::new(),
            pinned_codes: Vec::new(),
            no_code: Rc::from([]),
            symbols: BTreeMap::new(),
            step_limit: None,
            snapshot_writer: None,
            gc_counter: 0,
            gc_budget: MIN_GC_BUDGET,
            gc_stress: None,
            collections: 0,
            finished_turn: None,
            has_loop: false,
            actors: Vec::new(),
            current: 0,
            expats: Vec::new(),
            in_flight: Vec::new(),
            expat_index: BTreeMap::new(),
            free_expats: BTreeSet::new(),
            host_held_reported: false,
            host_held_counts: (0, 0, 0, 0),
            host_share_at_full: 0,
            callback_depth: 0,
            exhausted: None,
            host_references: BTreeSet::new(),
            exited: None,
            callback_idle: false,
            stop_rule: None,
            restored_in_idle_callback: false,
            stop_hits: Vec::new(),
            stopped: None,
            program_version: 0,
            checkpoint_every: 0,
            last_checkpoint: 0,
            checkpoint_pending: false,
            save_pending: None,
            interrupt_countdown: INTERRUPT_INTERVAL,
            safepoint_at: 0,
            incarnation_pending: false,
            clock: Clock::default(),
            lookup_cache: alloc::vec![None; LOOKUP_CACHE_SIZE],
            jit_threshold: 0,
            jit_names: false,
            jit_stop: None,
            jit_base: 0,
            jit_regs: alloc::boxed::Box::new(crate::compiler::Regs {
                epoch: 1,
                ..crate::compiler::Regs::default()
            }),
            small_integer_fast: [0; SMALL_INTEGER_FAST_PATHS],
            jit_targets: Vec::new(),
            jit_target_index: alloc::collections::BTreeMap::new(),
            jit_closure_targets: Vec::new(),
            jit_closure_target_index: alloc::collections::BTreeMap::new(),
        }
    }

    /// Clears the lookup cache, after anything that moves, forwards or
    /// changes program objects, and reloads what each frame keeps of its
    /// method (its literals and mixin), which such a change may also move.
    fn flush_lookup_cache(&mut self) {
        self.lookup_cache.fill(None);
        // Compiled code's inline caches go with it.
        self.jit_regs.epoch = self.jit_regs.epoch.wrapping_add(1).max(1);
        self.jit_targets.clear();
        self.jit_target_index.clear();
        self.jit_closure_targets.clear();
        self.jit_closure_target_index.clear();
        self.small_integer_fast = [0; SMALL_INTEGER_FAST_PATHS];
        let nil = self.nil();
        for f in &mut self.frames {
            (f.literals, f.mixin) = self
                .heap
                .method(f.method)
                .map_or((nil, nil), |m| (m.literals(), m.mixin()));
        }
    }

    /// Common send `k` (0 to 13) to two SmallIntegers, computed without a
    /// send when SmallInteger's method for it is the expected native and
    /// that native would answer: `None` otherwise (overflow, a zero
    /// divisor, a shift out of range), and the send happens as usual.
    fn small_integer_fast_path(&mut self, k: usize) -> Option<Value> {
        let len = self.stack.len();
        if k >= SMALL_INTEGER_FAST_PATHS || len < self.frames.last()?.lp + 2 {
            return None;
        }
        let a = self.stack[len - 2].as_small_integer()?;
        let b = self.stack[len - 1].as_small_integer()?;
        self.small_integer_op(k, a, b)
    }

    /// Common send `k` (below [`SMALL_INTEGER_FAST_PATHS`]) of SmallIntegers
    /// `a` and `b`, as [`Vm::small_integer_fast_path`] computes it.
    #[inline(always)]
    fn small_integer_op(&mut self, k: usize, a: i64, b: i64) -> Option<Value> {
        if self.small_integer_fast[k] == 0 {
            self.small_integer_fast[k] = if self.small_integer_native_is(k) {
                1
            } else {
                2
            };
        }
        if self.small_integer_fast[k] != 1 {
            return None;
        }
        let boolean =
            |vm: &Vm, t: bool| Some(vm.roles.get(if t { Role::True } else { Role::False }));
        let n = match k {
            0 => a.checked_add(b)?,
            1 => a.checked_sub(b)?,
            2 => a.checked_mul(b)?,
            3 => {
                if b == 0 {
                    return None;
                }
                let q = a.checked_div(b)?;
                if a % b != 0 && ((a < 0) != (b < 0)) {
                    q - 1
                } else {
                    q
                }
            }
            4 => {
                if b == 0 {
                    return None;
                }
                let r = a.checked_rem(b)?;
                if r != 0 && ((r < 0) != (b < 0)) {
                    r + b
                } else {
                    r
                }
            }
            5 => {
                if !(0..=62).contains(&b) {
                    return None;
                }
                let r = a << b;
                if r >> b != a {
                    return None;
                }
                r
            }
            6 => {
                if a < 0 || !(0..=63).contains(&b) {
                    return None;
                }
                a >> b
            }
            7 => a & b,
            8 => a | b,
            9 => return boolean(self, a < b),
            10 => return boolean(self, a > b),
            11 => return boolean(self, a <= b),
            12 => return boolean(self, a >= b),
            _ => return boolean(self, a == b),
        };
        Value::small_integer(n)
    }

    /// Whether SmallInteger's method for common selector `k` is the native
    /// [`Vm::small_integer_fast_path`] computes.
    fn small_integer_native_is(&self, k: usize) -> bool {
        let expected = [
            Native::IntegerAdd,
            Native::IntegerSubtract,
            Native::IntegerMultiply,
            Native::NumberFloorDivide,
            Native::NumberFloorModulo,
            Native::IntegerShiftLeft,
            Native::IntegerShiftRight,
            Native::IntegerBitAnd,
            Native::IntegerBitOr,
            Native::IntegerLess,
            Native::IntegerGreater,
            Native::IntegerLessEqual,
            Native::IntegerGreaterEqual,
            Native::NumberEqual,
        ][k];
        let table = self.roles.get(Role::CommonSelectors);
        let Some(&selector) = self.heap.array_elements(table).and_then(|e| e.get(2 * k)) else {
            return false;
        };
        let class = self.roles.get(Role::SmallIntegerClass);
        let Some(sel) = self.heap.string_bytes(selector) else {
            return false;
        };
        let Ok(Some(m)) = self.lookup_ordinary(class, sel) else {
            return false;
        };
        self.heap.method(m).is_some_and(|m| {
            m.header().kind == MethodKind::Native
                && Native::from_id(m.header().native) == Some(expected)
        })
    }

    /// Stress mode: with `Some(n)`, collect at the first safepoint after
    /// every `n` allocations (`n` = 1: after every allocation), so that a
    /// reference the VM holds across a safepoint without rooting it shows up
    /// at once (implementation plan, M3). `None` is normal scheduling.
    pub fn set_gc_stress(&mut self, interval: Option<u64>) {
        self.gc_stress = interval.map(|n| n.max(1));
        if let Some(n) = self.gc_stress {
            self.gc_budget = n;
        }
        self.safepoint_at = 0;
    }

    /// The allocations from the last clearing point to the next scheduled
    /// one (Eastasia design, section 3.2).
    pub fn clearing_budget(&self) -> u64 {
        self.gc_budget
    }

    /// Sets [`Vm::clearing_budget`]: a replay from a log's start sets what
    /// the recording began with.
    pub fn set_clearing_budget(&mut self, allocations: u64) {
        self.gc_budget = allocations.max(1);
        self.safepoint_at = 0;
    }

    /// The number of collections so far.
    pub fn collections(&self) -> u64 {
        self.collections
    }

    fn gc_due(&self) -> bool {
        let allocated = self.heap.allocation_counter() - self.gc_counter;
        allocated >= self.gc_budget
    }

    /// A full collection at a safepoint. The roots are the roles, the
    /// operand stack, the frames and the VM's own selector strings; every
    /// reference the VM holds is rewritten. The next scheduled collection
    /// comes after as many allocations as there are live objects (at least
    /// [`MIN_GC_BUDGET`]), so the heap stays within about twice its live size.
    ///
    /// This is the embedder's collection: it clears weak references and
    /// tells no host, so a recorded run must not use it. The program's
    /// collections are clearing points ([`Vm::clearing_point`]).
    pub fn collect_garbage(&mut self) -> gc::Statistics {
        let statistics = self.collect(Collection::Full);
        self.heap.take_cleared();
        self.clearing_point_passed(statistics);
        statistics
    }

    /// The clearing clock after a clearing point at which the VM's own
    /// collector decided: the next scheduled one comes after as many
    /// allocations as the VM likes (here: its stress interval, else as
    /// many as there are objects, [`MIN_GC_BUDGET`] at least). Only a
    /// clearing point moves the clock: a checkpoint's collection, or any
    /// other the VM makes for itself, does not.
    fn clearing_point_passed(&mut self, statistics: gc::Statistics) {
        self.gc_counter = self.heap.allocation_counter();
        self.gc_budget = self
            .gc_stress
            .unwrap_or(MIN_GC_BUDGET.max(statistics.after as u64));
        self.safepoint_at = 0;
    }

    /// A **clearing point** (Eastasia design, section 3.2): the only place
    /// weak references clear and ephemerons are mourned. If the host says
    /// what to clear (a replay), that is cleared, and the collection that
    /// follows clears nothing more. Otherwise the collector decides (a
    /// full collection with `full`, else a minor one), and the host is
    /// told what it cleared (a recording logs it). Either way the host
    /// and the VM agree on when the next scheduled clearing point is.
    fn clearing_point(&mut self, full: bool, host: &mut dyn Host) -> gc::Statistics {
        match host.weak_clearing() {
            Some(clearing) => {
                self.drop_expats(&clearing.dropped);
                self.apply_clearing(&clearing.cleared);
                let statistics = self.collect(Collection::KeepingWeak);
                self.gc_counter = self.heap.allocation_counter();
                self.gc_budget = clearing.next.max(1);
                self.safepoint_at = 0;
                self.release_host_references(host);
                statistics
            }
            None => {
                let dropped = host.dropped_expats();
                self.drop_expats(&dropped);
                let statistics = self.collect(if full {
                    Collection::Full
                } else {
                    Collection::Minor
                });
                self.clearing_point_passed(statistics);
                host.weak_cleared(&crate::host::Clearing {
                    cleared: self.heap.take_cleared(),
                    next: self.gc_budget,
                    dropped,
                });
                if full {
                    self.release_host_references(host);
                    self.report_host_held(host);
                    self.host_share_at_full = self.host_share();
                }
                statistics
            }
        }
    }

    /// After a full collection at a clearing point (expat lifetime design,
    /// section 5): tells the host which expats only it holds, in groups,
    /// with the references that only those expats reach
    /// ([`Host::host_held`]), so that it may hold those weakly until it
    /// enters through one of the group's expats. A host that was told of
    /// groups is told again at every full clearing point, if only that
    /// there are none, since that is when it makes everything strong again.
    fn report_host_held(&mut self, host: &mut dyn Host) {
        if self.host_references.is_empty() && !self.host_held_reported {
            return;
        }
        let found = if self.host_references.is_empty() || self.expat_index.is_empty() {
            gc::HostHeld {
                groups: Vec::new(),
                held: 0,
            }
        } else {
            let roots = self.roots_except_expats();
            let expats: Vec<Value> = self.expats.iter().map(|&(v, _)| v).collect();
            let (heap, roles) = (&self.heap, &self.roles);
            heap.host_held_groups(&roots, &expats, self.nil(), |v| {
                natives::alien_reference_in(heap, roles, v)
            })
        };
        self.host_held_counts = (
            found.held,
            found.groups.len(),
            found.groups.iter().map(|g| g.1.len()).sum(),
            self.host_held_counts.3 + 1,
        );
        self.host_held_reported = !found.groups.is_empty();
        host.host_held(&found.groups);
    }

    /// Rebuilds [`Vm::expat_index`] from the table, after objects moved.
    fn rebuild_expat_index(&mut self) {
        self.free_expats = self
            .expats
            .iter()
            .enumerate()
            .filter(|&(_, &(_, owner))| owner == FREE_EXPAT)
            .map(|(i, _)| i as u32)
            .collect();
        self.expat_index = self
            .expats
            .iter()
            .enumerate()
            .filter(|&(_, &(_, owner))| owner < FREE_EXPAT)
            .map(|(i, &(v, owner))| ((v.to_bits(), owner), i as u32))
            .collect();
    }

    /// Frees the expats the host says it can no longer enter through
    /// ([`Host::dropped_expats`]; expat lifetime design, section 4): their
    /// objects are no longer kept alive, and their numbers are given out
    /// again. A released expat's tombstone is freed too. A number that names
    /// no expat, or a free one, is ignored.
    fn drop_expats(&mut self, dropped: &[u32]) {
        let nil = self.nil();
        for &id in dropped {
            let Some(&(object, owner)) = self.expats.get(id as usize) else {
                continue;
            };
            if owner == FREE_EXPAT {
                continue;
            }
            if owner != RELEASED_EXPAT {
                self.expat_index.remove(&(object.to_bits(), owner));
            }
            self.expats[id as usize] = (nil, FREE_EXPAT);
            self.free_expats.insert(id);
        }
    }

    /// The expats, for measuring: how many still name an object, and how
    /// many numbers were ever given out (tombstones included).
    pub fn expat_counts(&self) -> (usize, usize) {
        let live = self
            .expats
            .iter()
            .filter(|&&(_, owner)| owner < FREE_EXPAT)
            .count();
        (live, self.expats.len())
    }

    /// What the last full clearing point found, for measuring: how many
    /// expats only the host held, in how many groups that weaken
    /// references, and how many references those groups weaken (expat
    /// lifetime design, section 5); and how many reports there were.
    pub fn host_held_counts(&self) -> (usize, usize, usize, u64) {
        self.host_held_counts
    }

    /// Diagnostic: what keeps the host references that the VM's own roots
    /// reach (phase 1 of the expat lifetime design's two-phase mark) alive.
    /// Counts the shortest paths to them by their first `head` objects from
    /// the root, and by their last `tail` objects; answers the `top` most
    /// common of each, one per line.
    pub fn retention_report(&self, head: usize, tail: usize, top: usize) -> String {
        let text = |v: Value| {
            self.heap.string_bytes(v).map_or(String::from("?"), |b| {
                String::from_utf8_lossy(b).into_owned()
            })
        };
        let describe = |v: Value| -> String {
            if let Some(c) = self.heap.closure(v) {
                return alloc::format!("[{}]", self.method_name(c.defining()));
            }
            if let Some(a) = self.heap.activation(v) {
                return alloc::format!("act {}", self.method_name(a.method()));
            }
            if self.heap.method(v).is_some() {
                return alloc::format!("method {}", self.method_name(v));
            }
            let class = self.class_of(v);
            match self.heap.behavior(class) {
                Some(b) => {
                    let name = text(b.name());
                    match self.heap.behavior(self.class_of(class)) {
                        Some(_) if self.heap.behavior(v).is_some() => {
                            alloc::format!("class {}", text(self.heap.behavior(v).unwrap().name()))
                        }
                        _ => name,
                    }
                }
                None => String::from("?"),
            }
        };
        let mut labels: Vec<String> = self
            .roles
            .pairs()
            .map(|(r, _)| alloc::format!("role {}", r.name()))
            .collect();
        labels.extend(self.stack.iter().map(|_| String::from("stack")));
        for _ in &self.frames {
            labels.push(String::from("frame"));
        }
        let roots = self.roots_except_expats();
        while labels.len() < roots.len() {
            labels.push(String::from("frame/actor/symbol"));
        }
        let (heap, roles) = (&self.heap, &self.roles);
        let mut heads: BTreeMap<String, (usize, BTreeSet<u64>, BTreeSet<u64>)> = BTreeMap::new();
        let mut tails: BTreeMap<String, usize> = BTreeMap::new();
        let mut total = 0usize;
        heap.paths_to(
            &roots,
            |v| natives::alien_reference_in(heap, roles, v).is_some(),
            |root, path| {
                total += 1;
                let mut h = labels[root].clone();
                for &v in path.iter().take(head) {
                    h.push_str(" > ");
                    h.push_str(&describe(v));
                }
                let e = heads.entry(h).or_default();
                e.0 += 1;
                if let Some(&v) = path.get(head) {
                    e.1.insert(v.to_bits());
                }
                if let Some(&v) = path.get(head.wrapping_sub(1)) {
                    e.2.insert(v.to_bits());
                }
                let mut t = String::new();
                for &v in &path[path.len().saturating_sub(tail)..] {
                    t.push_str(" > ");
                    t.push_str(&describe(v));
                }
                *tails
                    .entry(alloc::format!("len {:>3}{t}", path.len().min(999)))
                    .or_default() += 1;
            },
        );
        let mut out = alloc::format!("{total} Aliens reached from the roots\n");
        // By head, with how many distinct objects follow the head.
        let heads: BTreeMap<String, usize> = heads
            .into_iter()
            .map(|(h, (n, next, last))| {
                (
                    alloc::format!("{h} ({} distinct last, {} next)", last.len(), next.len()),
                    n,
                )
            })
            .collect();
        for (title, map) in [("BY HEAD", &heads), ("BY TAIL", &tails)] {
            out.push_str(title);
            out.push('\n');
            let mut v: Vec<(&String, &usize)> = map.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            for (s, n) in v.into_iter().take(top) {
                out.push_str(&alloc::format!("{n:>7} {s}\n"));
            }
        }
        out
    }

    /// `vm releaseExpat: object`: makes the running actor's expat for
    /// `object` a tombstone, so that the host can no longer reach `object`
    /// through it and it no longer keeps `object` alive. Its number is not
    /// reused: the host may still hold a function that names it, and a
    /// call through that must fail ([`HostError::Dead`]), not run another
    /// object (expat lifetime design, section 3.1). Answers whether there
    /// was such an expat.
    fn release_expat(&mut self, object: Value) -> bool {
        let Some(id) = self
            .expat_index
            .remove(&(object.to_bits(), self.current as u32))
        else {
            return false;
        };
        let nil = self.nil();
        self.expats[id as usize] = (nil, RELEASED_EXPAT);
        true
    }

    /// After a full collection at a clearing point (FFI design, section 6,
    /// as in Eastasia): tells the host which of the references it handed
    /// this VM no Alien holds any more ([`Host::released`]), so that it can
    /// let go of their objects. Only a full collection leaves the heap
    /// holding nothing but live objects, so only it can tell. The program
    /// never sees a reference again once no Alien holds it, so the host
    /// may reuse its number; and since the program never observes a
    /// release, a recording does not log it.
    fn release_host_references(&mut self, host: &mut dyn Host) {
        if self.host_references.is_empty() {
            return;
        }
        let mut alive = BTreeSet::new();
        let (heap, roles) = (&self.heap, &self.roles);
        heap.for_each_object(|v| {
            if let Some(r) = natives::alien_reference_in(heap, roles, v) {
                alive.insert(r);
            }
        });
        let (kept, released): (BTreeSet<u32>, Vec<u32>) = {
            let mut kept = BTreeSet::new();
            let mut released = Vec::new();
            for &r in &self.host_references {
                if alive.contains(&r) {
                    kept.insert(r);
                } else {
                    released.push(r);
                }
            }
            (kept, released)
        };
        self.host_references = kept;
        if !released.is_empty() {
            host.released(&released);
        }
    }

    /// Clears what a log says was cleared: elements of WeakArrays, and
    /// Ephemerons, named by their hash numbers ([`crate::host::Clearing`]).
    fn apply_clearing(&mut self, cleared: &[(u64, u32)]) {
        if cleared.is_empty() {
            return;
        }
        let nil = self.nil();
        let mut wanted: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
        for &(number, index) in cleared {
            wanted.entry(number).or_default().push(index);
        }
        for v in self.heap.objects() {
            if !matches!(
                self.heap.format(v),
                Some(Format::WeakArray | Format::Ephemeron)
            ) {
                continue;
            }
            let Some(number) = self.heap.hash_word(v).and_then(|w| w.checked_sub(1)) else {
                continue;
            };
            let Some(indices) = wanted.get(&number) else {
                continue;
            };
            for &index in indices {
                if index == crate::host::MOURNED {
                    for i in 0..3 {
                        self.heap.set_ephemeron_field(v, i, nil);
                    }
                } else if let Some(e) = self
                    .heap
                    .fields_mut(v)
                    .and_then(|f| f.get_mut(index as usize))
                {
                    *e = nil;
                }
            }
        }
    }

    /// A collection the allocation budget schedules: minor, unless a full
    /// one is due (EURASIA_NURSERY_DESIGN_2026-11-19.md section 2). Under
    /// stress, every fourth is full, so that both kinds run.
    /// The arena is past its word limit ([`Heap::under_pressure`]): a
    /// full collection outside the schedule, which, like a checkpoint's,
    /// clears no weak reference and does not move the clearing clock (a
    /// recording's clearing points stay where the schedule put them). If
    /// the live objects then take more than three quarters of the limit,
    /// the VM is out of memory ([`VmError::OutOfMemory`]), for good.
    fn relieve_pressure(&mut self) -> Result<(), VmError> {
        if let Some(e) = &self.exhausted {
            return Err(e.clone());
        }
        self.collect(Collection::KeepingWeak);
        self.heap.pressure = false;
        let (live, limit) = (self.heap.words.len(), self.heap.word_limit());
        if live > limit / 4 * 3 {
            let e = VmError::OutOfMemory { live, limit };
            self.exhausted = Some(e.clone());
            self.heap.pressure = true;
            return Err(e);
        }
        Ok(())
    }

    /// Sets the arena's word limit ([`Heap::word_limit`]).
    pub fn set_word_limit(&mut self, words: usize) {
        self.heap.set_word_limit(words);
    }

    fn scheduled_collection(&mut self, host: &mut dyn Host) -> gc::Statistics {
        let full = self.heap.full_collection_due()
            || self.host_share() > 2 * self.host_share_at_full.max(MIN_HOST_SHARE)
            || (self.gc_stress.is_some() && self.collections % 4 == 3);
        self.clearing_point(full, host)
    }

    /// The host references and live expats the VM holds. Only a full
    /// clearing point lets go of them (expat lifetime design, section 5.6),
    /// and they can pile up while the heap's old objects do not double (a
    /// page that renders over and over), so a full one is also due when
    /// they have doubled since the last.
    fn host_share(&self) -> usize {
        self.host_references.len() + self.expat_index.len()
    }

    fn collect(&mut self, kind: Collection) -> gc::Statistics {
        let roots = self.roots();
        let nil = self.roles.get(Role::Nil);
        let (fwd, statistics) = match kind {
            Collection::Full => self.heap.collect(&roots, nil),
            Collection::Minor => self.heap.collect_minor(&roots, nil),
            Collection::KeepingWeak => self.heap.collect_keeping_weak(&roots, nil),
        };
        for e in &mut self.expats {
            e.0 = fwd.forward(e.0);
        }
        self.rebuild_expat_index();
        for a in &mut self.actors {
            a.message_loop = fwd.forward(a.message_loop);
            for v in a.mailbox.iter_mut() {
                *v = fwd.forward(*v);
            }
        }
        let pairs: Vec<(Role, Value)> = self.roles.pairs().collect();
        for (role, v) in pairs {
            self.roles.set(role, fwd.forward(v));
        }
        for v in &mut self.stack {
            *v = fwd.forward(*v);
        }
        for f in &mut self.frames {
            f.method = fwd.forward(f.method);
            f.receiver = fwd.forward(f.receiver);
            f.activation = f.activation.map(|v| fwd.forward(v));
            f.closure = f.closure.map(|v| fwd.forward(v));
        }
        for v in self.symbols.values_mut() {
            *v = fwd.forward(*v);
        }
        for v in &mut self.in_flight {
            *v = fwd.forward(*v);
        }
        // Pinned code goes once no frame runs any of it.
        if !self.pinned_codes.is_empty() && self.frames.iter().all(|f| f.code == 0) {
            self.pinned_codes.clear();
        }
        self.flush_lookup_cache();
        self.safepoint_at = 0;
        self.collections += 1;
        statistics
    }

    /// The heap and roles a snapshot saves: what the roles reach, collected
    /// into a copy. A saved image has no frames (snapshot format, section
    /// 5), so objects only the running program's frames reach are not
    /// saved; the running program is not disturbed.
    fn snapshot_heap(&self) -> (Heap, Roles) {
        let mut heap = self.heap.clone();
        let roots: Vec<Value> = self.roles.pairs().map(|(_, v)| v).collect();
        let (fwd, _) = heap.collect(&roots, self.roles.get(Role::Nil));
        let mut roles = self.roles.clone();
        let pairs: Vec<(Role, Value)> = self.roles.pairs().collect();
        for (role, v) in pairs {
            roles.set(role, fwd.forward(v));
        }
        (heap, roles)
    }

    /// The heap and roles of a genesis image of what `root` reaches
    /// (`genesisImageFrom:replacing:keepingSources:`; build and deploy design,
    /// section 4.3), collected into a copy; the running program is not
    /// disturbed. In the copy, every reference to the first object of a pair
    /// becomes one to the second (the kernel module, which the classes it
    /// encloses refer to, becomes the copy the entry is in). The roles are
    /// the running ones, so reached through the same objects, except that
    /// `root` is the entry and there is no message loop, platform template,
    /// restore handler, incarnation or lineage: genesis makes those. Objects
    /// keep their sequence numbers, so identity hashes are unchanged. Without
    /// `keep_sources`, methods (and lazy slots' metadata) and class headers
    /// have no sources.
    fn genesis_heap(
        &self,
        root: Value,
        pairs: &[(Value, Value)],
        keep_sources: bool,
    ) -> (Heap, Roles) {
        let mut heap = self.heap.clone();
        let map: BTreeMap<u64, Value> = pairs
            .iter()
            .filter(|(o, n)| o != n)
            .filter_map(|(o, n)| o.as_reference().map(|i| (i, *n)))
            .collect();
        let forward = |v: Value| match v.as_reference() {
            Some(i) => map.get(&i).copied().unwrap_or(v),
            None => v,
        };
        if !map.is_empty() {
            heap.forward_identities(&forward);
        }
        let nil = self.nil();
        let mut roles = self.roles.clone();
        let running: Vec<(Role, Value)> = self.roles.pairs().collect();
        for (role, v) in running {
            roles.set(role, forward(v));
        }
        roles.set(Role::Entry, forward(root));
        for role in [
            Role::MessageLoop,
            Role::PlatformTemplate,
            Role::RestoreHandler,
            Role::Incarnation,
            Role::Lineage,
        ] {
            roles.set(role, nil);
        }
        // Sources go before the collection, so that the cut strings die
        // with it, and so that the nil written is the copy's: the collection
        // slides objects down, and the image writer puts every program
        // object before nil, so nil moves whenever one of them dies (an
        // application that reaches less than the running program).
        if !keep_sources {
            for v in heap.objects() {
                if let Some(m) = heap.method(v) {
                    let source = m.source();
                    if heap.string_bytes(source).is_some() {
                        heap.set_method_field(v, 3, nil);
                    } else if let Some(slots) = heap.regular_slots_mut(source) {
                        // A lazy slot's metadata: {source. isLazy}.
                        if let Some(s) = slots.first_mut() {
                            *s = nil;
                        }
                    }
                } else if let Some(m) = heap.mixin(v) {
                    // The library field: {nested mixins. access. factory. header source}.
                    let library = m.library();
                    if let Some(fields) = heap.array_elements_mut(library)
                        && fields.len() == 4
                    {
                        fields[3] = nil;
                    }
                }
            }
        }
        let roots: Vec<Value> = roles.pairs().map(|(_, v)| v).collect();
        let (fwd, _) = heap.collect(&roots, nil);
        let held: Vec<(Role, Value)> = roles.pairs().collect();
        for (role, v) in held {
            roles.set(role, fwd.forward(v));
        }
        (heap, roles)
    }

    /// Every value the VM holds outside the heap: the roots of a collection.
    fn roots(&self) -> Vec<Value> {
        // The order is that of the canonical walk (`allInstancesOf:`): the
        // roles, then the machine state as a checkpoint writes it.
        let mut roots = self.roots_except_expats();
        let at = roots.len() - self.symbols.len();
        roots.splice(at..at, self.expats.iter().map(|&(c, _)| c));
        roots
    }

    /// The roots but the expats' objects: phase 1 of the expat lifetime
    /// design's two-phase mark (section 5.2).
    fn roots_except_expats(&self) -> Vec<Value> {
        let mut roots: Vec<Value> = self.roles.pairs().map(|(_, v)| v).collect();
        roots.extend(self.stack.iter().copied());
        for f in &self.frames {
            roots.extend([f.method, f.receiver]);
            roots.extend(f.activation);
            roots.extend(f.closure);
        }
        for a in &self.actors {
            roots.push(a.message_loop);
            roots.extend(a.mailbox.iter().copied());
        }
        roots.extend(self.in_flight.iter().copied());
        roots.extend(self.symbols.values().copied());
        roots
    }

    /// The VM as a checkpoint saves it (M7 design, section 3.2): a copy of
    /// the heap holding everything the VM's roots reach, weakly or strongly
    /// (so that weak observations clear at the same collections as in the
    /// uninterrupted run), its roles, and the machine state, all in the
    /// copy's terms. The running VM is not disturbed.
    pub fn checkpoint_image(&self) -> (Heap, Roles, MachineState) {
        let mut heap = self.heap.clone();
        let (fwd, _) = heap.collect_keeping_weak(&self.roots(), self.nil());
        let f = |v: Value| fwd.forward(v);
        let mut roles = self.roles.clone();
        let pairs: Vec<(Role, Value)> = self.roles.pairs().collect();
        for (role, v) in pairs {
            roles.set(role, f(v));
        }
        let state = MachineState {
            stack: self.stack.iter().map(|&v| f(v)).collect(),
            frames: self
                .frames
                .iter()
                .map(|fr| FrameState {
                    serial: fr.serial,
                    method: f(fr.method),
                    receiver: f(fr.receiver),
                    bp: fr.bp as u64,
                    arg_count: fr.arg_count as u64,
                    lp: fr.lp as u64,
                    ip: fr.ip as u64,
                    activation: fr.activation.get().map(f),
                    closure: fr.closure.get().map(f),
                })
                .collect(),
            actors: self
                .actors
                .iter()
                .map(|a| ActorState {
                    message_loop: f(a.message_loop),
                    mailbox: a.mailbox.iter().map(|&v| f(v)).collect(),
                    wakeup: a.wakeup,
                    poked: a.poked,
                })
                .collect(),
            current: self.current as u64,
            expats: self.expats.iter().map(|&(c, o)| (f(c), o)).collect(),
            symbols: self
                .symbols
                .iter()
                .map(|(&k, &v)| (String::from(k), f(v)))
                .collect(),
            next_serial: self.jit_regs.serial,
            gc_counter: self.gc_counter,
            gc_budget: self.gc_budget,
            collections: self.collections,
            finished_turn: self.finished_turn,
            has_loop: self.has_loop,
            program_version: self.program_version,
            checkpoint_every: self.checkpoint_every,
            last_checkpoint: self.last_checkpoint,
            clock: self.clock,
        };
        (heap, roles, state)
    }

    /// A VM restored from a checkpoint (`checkpoint_image`, or a loaded
    /// one): [`Vm::continue_run`] continues it.
    pub fn restore(heap: Heap, roles: Roles, state: MachineState) -> Vm {
        let mut vm = Vm::new(heap, roles);
        let nil = vm.nil();
        vm.stack = state.stack;
        vm.frames = state
            .frames
            .into_iter()
            .map(|fr| Frame {
                serial: fr.serial,
                method: fr.method,
                code: 0,
                literals: vm.heap.method(fr.method).map_or(nil, |m| m.literals()),
                mixin: vm.heap.method(fr.method).map_or(nil, |m| m.mixin()),
                receiver: fr.receiver,
                bp: fr.bp as usize,
                arg_count: fr.arg_count as usize,
                lp: fr.lp as usize,
                ip: fr.ip as usize,
                activation: fr.activation.into(),
                closure: fr.closure.into(),
            })
            .collect();
        vm.actors = state
            .actors
            .into_iter()
            .map(|a| Actor {
                message_loop: a.message_loop,
                mailbox: a.mailbox.into_iter().collect(),
                wakeup: a.wakeup,
                poked: a.poked,
            })
            .collect();
        vm.current = state.current as usize;
        vm.expats = state.expats;
        vm.rebuild_expat_index();
        // The VM's selector names are static strings; a restored VM's are
        // the checkpoint's, kept for its life.
        vm.symbols = state
            .symbols
            .into_iter()
            .map(|(k, v)| (&*alloc::boxed::Box::leak(k.into_boxed_str()), v))
            .collect();
        vm.jit_regs.serial = state.next_serial;
        vm.gc_counter = state.gc_counter;
        vm.gc_budget = state.gc_budget;
        vm.collections = state.collections;
        vm.finished_turn = state.finished_turn;
        vm.has_loop = state.has_loop;
        vm.program_version = state.program_version;
        vm.checkpoint_every = state.checkpoint_every;
        vm.last_checkpoint = state.last_checkpoint;
        vm.clock = state.clock;
        let boundary = vm.roles.get(Role::CallbackDispatchMethod);
        vm.restored_in_idle_callback = vm.frames.first().is_some_and(|f| f.method == boundary);
        vm
    }

    /// Continues a restored VM: the turn under way when the checkpoint was
    /// taken, or, for a checkpoint taken while idle (at a resume), that
    /// resume. Answers as [`Vm::run`] does.
    pub fn continue_run(&mut self, host: &mut dyn Host) -> Result<Completion, VmError> {
        if self.incarnation_pending {
            self.incarnation_pending = false;
            self.begin_incarnation(host);
            // Time goes on from the last reading the image had seen.
            self.clock.restart(host.monotonic_nanos());
        }
        if let Some(code) = self.exited {
            return Ok(Completion::Exited(code));
        }
        if self.frames.is_empty()
            && let Some(done) = self.next_turn(host)?
        {
            return Ok(done);
        }
        self.event_loop(host)
    }

    /// Sets the checkpoint policy: a checkpoint at the first safepoint after
    /// every `allocations` allocations; 0 is none (`vm checkpointPolicy:`).
    pub fn set_checkpoint_policy(&mut self, allocations: u64) {
        self.checkpoint_every = allocations;
        self.last_checkpoint = self.heap.allocation_counter();
        self.safepoint_at = 0;
    }

    /// The allocation count at which [`Vm::gc_due`] or
    /// [`Vm::checkpoint_due`] can next be true, if nothing else changes.
    /// Inside a callback only a collection counts: no checkpoint is taken
    /// there (its safepoints cannot take one), so a pending one must not
    /// keep a safepoint due, or compiled code would hand every frame back
    /// to the callback's loop at every call. The outermost callback's end
    /// makes the safepoint due again (`HostCallbacks::callback`).
    fn next_safepoint(&self) -> u64 {
        let in_callback = self.callback_depth > 0;
        if self.checkpoint_pending && !in_callback {
            return 0;
        }
        let gc = self
            .gc_counter
            .saturating_add(self.gc_budget)
            .min(self.stop_allocation());
        let checkpoint = if self.checkpoint_every == 0 || in_callback {
            u64::MAX
        } else {
            self.last_checkpoint.saturating_add(self.checkpoint_every)
        };
        gc.min(checkpoint)
    }

    fn checkpoint_due(&self) -> bool {
        self.checkpoint_pending
            || (self.checkpoint_every != 0
                && self.heap.allocation_counter() - self.last_checkpoint >= self.checkpoint_every)
    }

    /// Takes a checkpoint and hands it to the host (M7 design, section 3.3),
    /// at a safepoint with no host operation under way. The counters are
    /// updated whether or not the host wants it, so that recording does not
    /// change the run.
    ///
    /// A checkpoint that `saveImage:` asked for is also handed to the host
    /// to save, and the restore handler is then told, in a turn of its own:
    /// the image is taken first, so a restore of it is not told.
    fn take_checkpoint(&mut self, host: &mut dyn Host) {
        // The running heap becomes what a restore of this checkpoint has: the
        // checkpoint's collection, everything old after it. Whether or not
        // anyone records, so that recording does not change the run.
        self.collect(Collection::KeepingWeak);
        self.checkpoint_pending = false;
        self.last_checkpoint = self.heap.allocation_counter();
        self.safepoint_at = 0;
        let save = self.save_pending.take();
        let wanted = host.wants_checkpoints();
        if let Some(write) = self.snapshot_writer
            && (wanted || save.is_some())
        {
            let (heap, roles, state) = self.checkpoint_image();
            let bytes = write(&heap, &roles, Some(&state));
            match save {
                Some(name) => {
                    if wanted {
                        host.checkpoint(bytes.clone());
                    }
                    host.save_image(&name, bytes);
                    self.notify_restore_handler("imageSaved");
                }
                None => host.checkpoint(bytes),
            }
        }
    }

    /// Queues a turn that sends `selector` to the restore handler (role 40),
    /// if the program set one.
    fn notify_restore_handler(&mut self, selector: &'static str) {
        self.notify_restore_handler_with(selector, Vec::new());
    }

    /// [`Vm::notify_restore_handler`], with arguments.
    fn notify_restore_handler_with(&mut self, selector: &'static str, arguments: Vec<Value>) {
        let nil = self.nil();
        let handler = self.roles.get(Role::RestoreHandler);
        if handler != nil && !self.actors.is_empty() {
            let selector = self.symbol(selector);
            let array_class = self.roles.get(Role::ArrayClass);
            let space = Space::Actor(0);
            // A packet: receiver, selector, resolver, then the arguments.
            let mut packet_slots = alloc::vec![handler, selector, nil];
            packet_slots.extend(arguments);
            let packet = self
                .heap
                .allocate(array_class, space, Body::Array(packet_slots));
            self.actors[0].mailbox.push_back(packet);
        }
    }

    /// After a restore into a new host (M7 design, section 3.4; contract
    /// design, section 6): every Alien but the host's undefined and global
    /// objects is dead, and lazy slots holding a dead Alien are reset, so
    /// that their next read looks the host object up again. Then the
    /// restore handler, if the program set one, is sent `restored` in a turn
    /// of its own, after the turn under way.
    pub fn restored_into_new_host(&mut self) {
        self.incarnation_pending = true;
        let alien_class = self.roles.get(Role::AlienClass);
        let nil = self.nil();
        let dead = Value::small_integer(-1).expect("small");
        let mut dead_aliens = alloc::collections::BTreeSet::new();
        for v in self.heap.objects() {
            if self.heap.class(v) == Some(alien_class)
                && let Some(slots) = self.heap.regular_slots_mut(v)
                && slots.len() == 1
                && slots[0]
                    .as_small_integer()
                    .is_some_and(|r| r > crate::host::HOST_GLOBAL as i64)
            {
                slots[0] = dead;
                dead_aliens.insert(v.as_reference().expect("an object"));
            }
        }
        // Each class's lazy cache slots (psoup names them x`cache`slot).
        let mut lazy: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for v in self.heap.objects() {
            let class = match self.heap.format(v) {
                Some(Format::Regular) => self.heap.class(v).expect("an object"),
                _ => continue,
            };
            let key = class.as_reference().unwrap_or(u64::MAX);
            let slots = match lazy.get(&key) {
                Some(s) => s.clone(),
                None => {
                    let s = self.lazy_slot_indices(class);
                    lazy.insert(key, s.clone());
                    s
                }
            };
            if slots.is_empty() {
                continue;
            }
            if let Some(values) = self.heap.regular_slots_mut(v) {
                for &j in &slots {
                    if j < values.len()
                        && values[j]
                            .as_reference()
                            .is_some_and(|r| dead_aliens.contains(&r))
                    {
                        values[j] = nil;
                    }
                }
            }
        }
        // The kernel asks the new host how it names methods.
        if let Some((kernel, i)) = self.host_names_slot() {
            let kernel_class = self.heap.class(kernel).expect("an object");
            let kernels: Vec<Value> = self
                .heap
                .objects()
                .filter(|&v| self.heap.class(v) == Some(kernel_class))
                .collect();
            for k in kernels {
                if let Some(values) = self.heap.regular_slots_mut(k)
                    && i < values.len()
                {
                    values[i] = nil;
                }
            }
            // A cached decision was made for the old host.
            self.flush_lookup_cache();
        }
        self.notify_restore_handler("restored");
    }

    /// The kernel's slot `hostNamesFully` (the answer `hostNamesMethodsFully`
    /// keeps: nil until the host is asked, then whether it names methods by
    /// whole selectors): the kernel module holding it, which encloses the
    /// Alien class, and the slot's index; `None` for a kernel without it.
    fn host_names_slot(&self) -> Option<(Value, usize)> {
        let alien_class = self.roles.get(Role::AlienClass);
        let kernel = self.heap.behavior(alien_class)?.enclosing_object();
        let class = self.heap.class(kernel)?;
        let mixin = self.heap.mixin(self.heap.behavior(class)?.mixin())?;
        let names = self.heap.array_elements(mixin.slot_names())?;
        // A slot's name, or a triple {name. isMutable. access}, as in
        // `lazy_slot_indices`.
        let k = names.iter().position(|&declaration| {
            let name = match self.heap.array_elements(declaration) {
                Some(triple) if !triple.is_empty() => triple[0],
                _ => declaration,
            };
            self.heap.string_bytes(name) == Some(&b"hostNamesFully"[..])
        })?;
        let slots = self.heap.regular_slots(kernel)?;
        let index = slots.len().checked_sub(names.len())? + k;
        Some((kernel, index))
    }

    /// Begins an incarnation (contract design, section 6): every start, a
    /// cold one or a restore into a new host, mints a fresh id from host
    /// entropy (an input, so a replay reproduces it), and the id the image
    /// was saved with becomes the lineage. A replay continuing from a
    /// checkpoint is the same incarnation, and keeps both.
    fn begin_incarnation(&mut self, host: &mut dyn Host) {
        let saver = self.roles.get(Role::Incarnation);
        self.roles.set(Role::Lineage, saver);
        let mut id = [0u8; 16];
        host.random_bytes(&mut id);
        let class = self.roles.get(Role::ByteArrayClass);
        let v = self
            .heap
            .allocate(class, Space::Actor(0), Body::Bytes(id.to_vec()));
        self.roles.set(Role::Incarnation, v);
    }

    /// The indices of a class's lazy cache slots, in its instances.
    fn lazy_slot_indices(&self, class: Value) -> Vec<usize> {
        let mut chain = Vec::new();
        let mut c = class;
        while let Some(b) = self.heap.behavior(c) {
            chain.push(b.mixin());
            c = b.superclass();
        }
        let mut indices = Vec::new();
        let mut index = 0;
        for &mixin in chain.iter().rev() {
            let Some(m) = self.heap.mixin(mixin) else {
                return Vec::new();
            };
            let names = self.heap.array_elements(m.slot_names()).unwrap_or(&[]);
            for &declaration in names {
                // A slot's name, or since M6 a triple {name. isMutable.
                // access}.
                let name = match self.heap.array_elements(declaration) {
                    Some(triple) if !triple.is_empty() => triple[0],
                    _ => declaration,
                };
                if self
                    .heap
                    .string_bytes(name)
                    .is_some_and(|b| b.ends_with(b"`cache`slot"))
                {
                    indices.push(index);
                }
                index += 1;
            }
        }
        indices
    }

    /// Time travel, tier 2 (newspeak's
    /// `EURASIA_TIME_TRAVEL_DESIGN_2026-11-30.md`, section 7): the stop a
    /// replay watches for, or none. Clears the hits counted so far. A stop
    /// falls only where no host operation is under way (a turn, or a
    /// callback from the host while the VM was idle), so that its moment,
    /// a checkpoint, can be restored; a hit elsewhere is not counted.
    pub fn set_stop_rule(&mut self, rule: Option<StopRule>) {
        self.stop_rule = rule.map(alloc::boxed::Box::new);
        self.stop_hits.clear();
        self.safepoint_at = 0;
    }

    /// The allocation count at each hit of the stop rule's selector so far.
    pub fn stop_hits(&self) -> &[u64] {
        &self.stop_hits
    }

    /// The moment the replay stopped at (a checkpoint), once, after the run
    /// ended with [`VmError::Stopped`].
    pub fn take_stopped(&mut self) -> Option<Vec<u8>> {
        self.stopped.take()
    }

    /// Whether the run stopped at its stop.
    pub fn has_stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// The allocation counter: the clock of moments within a turn.
    pub fn allocations(&self) -> u64 {
        self.heap.allocation_counter()
    }

    /// Whether a stop may fall here: no host operation under way.
    fn may_stop(&self) -> bool {
        self.callback_depth == 0 || (self.callback_depth == 1 && self.callback_idle)
    }

    /// The allocation count the stop rule stops at, if any (else the end of
    /// time), for [`Vm::next_safepoint`].
    fn stop_allocation(&self) -> u64 {
        self.stop_rule
            .as_deref()
            .and_then(|r| r.at_allocation)
            .unwrap_or(u64::MAX)
    }

    fn stop_due(&self) -> bool {
        self.stop_rule.is_some()
            && self.heap.allocation_counter() >= self.stop_allocation()
            && self.may_stop()
    }

    /// A method just activated (its frame on top): a hit if its selector is
    /// the rule's, and the stop if it is the hit the rule names.
    fn stop_at_activation(&mut self, method: Value) -> Result<(), VmError> {
        let Some(rule) = self.stop_rule.as_deref() else {
            return Ok(());
        };
        let (Some(selector), hit) = (rule.selector.as_deref(), rule.hit) else {
            return Ok(());
        };
        if !self.may_stop() {
            return Ok(());
        }
        let matches = self
            .heap
            .method(method)
            .and_then(|m| self.heap.string_bytes(m.selector()))
            .is_some_and(|b| b == selector.as_bytes());
        if !matches {
            return Ok(());
        }
        self.stop_hits.push(self.heap.allocation_counter());
        if hit != 0 && self.stop_hits.len() as u64 == hit {
            return Err(self.stop_now());
        }
        Ok(())
    }

    /// Takes the moment (a checkpoint, the frames as they are) and ends the
    /// rule: the run then ends with [`VmError::Stopped`].
    fn stop_now(&mut self) -> VmError {
        let Some(write) = self.snapshot_writer else {
            return VmError::Malformed("a stop needs a snapshot writer");
        };
        let (heap, roles, state) = self.checkpoint_image();
        self.stopped = Some(write(&heap, &roles, Some(&state)));
        self.stop_rule = None;
        VmError::Stopped
    }

    /// Restored from a moment a replay stopped at (time travel, tier 2):
    /// the thread that was running there stops for the debugger. Its frames
    /// leave the stack, each becoming a detached activation (as an unhandled
    /// exception's do), and the restore handler is sent `stoppedAt:` with
    /// the top one, in a turn of its own after `restored`
    /// ([`Vm::restored_into_new_host`] first). Refused, changing nothing,
    /// when there is no thread, or no restore handler to hand it to (the
    /// program set none: `Actors>>whenRestored:`).
    pub fn stop_for_debugger(&mut self) -> Result<(), &'static str> {
        let Some(top) = self.frames.len().checked_sub(1) else {
            return Err("no thread was running at the moment");
        };
        if self.roles.get(Role::RestoreHandler) == self.nil() || self.actors.is_empty() {
            return Err(
                "the program has no restore handler (Actors>>whenRestored:) to hand the stopped thread to",
            );
        }
        let activation = self.ensure_activation(top);
        self.detach_all_frames();
        self.stack.clear();
        self.restored_in_idle_callback = false;
        self.notify_restore_handler_with("stoppedAt:", alloc::vec![activation]);
        Ok(())
    }

    /// Supplies the snapshot writer that `vm snapshot` uses.
    pub fn set_snapshot_writer(&mut self, writer: SnapshotWriter) {
        self.snapshot_writer = Some(writer);
    }

    /// Limits a run to `limit` instructions; `None` (the default) is no
    /// limit. A watchdog for embedders and for tests of untrusted images.
    pub fn set_step_limit(&mut self, limit: Option<u64>) {
        self.step_limit = limit;
    }

    fn nil(&self) -> Value {
        self.roles.get(Role::Nil)
    }

    /// Runs the program with an Array of the argument strings.
    ///
    /// An image with a message loop (the MessageLoop role is not nil) runs
    /// as psoup's do: the VM delivers the arguments as the startup message,
    /// `messageLoop dispatchMessage: args port: nil`, and every turn ends
    /// with `finish:`, naming the next timer. The VM then waits for that
    /// time and dispatches again (`dispatchMessage: nil port: nil`); with no
    /// timer (and, until ports, M4, nothing else to wait for) the run is over.
    /// An image without one (first light) sends the entry `main:args:` with
    /// the VM mirror, and the run is over when that returns.
    pub fn run(&mut self, host: &mut dyn Host, args: &[&str]) -> Result<Completion, VmError> {
        self.begin_incarnation(host);
        let strings: Vec<Value> = args.iter().map(|a| self.new_string(a)).collect();
        let array_class = self.roles.get(Role::ArrayClass);
        let args_array = self.heap.allocate(
            array_class,
            Space::Actor(self.current as u32),
            Body::Array(strings),
        );
        self.stack.clear();
        self.frames.clear();
        let message_loop = self.roles.get(Role::MessageLoop);
        let has_loop = message_loop != self.nil();
        self.actors = alloc::vec![Actor {
            message_loop,
            mailbox: VecDeque::new(),
            wakeup: 0,
            poked: false,
        }];
        self.current = 0;
        self.has_loop = has_loop;
        if has_loop {
            if let Some(done) = self.dispatch(args_array, host)? {
                return Ok(done);
            }
        } else {
            let entry = self.roles.get(Role::Entry);
            let vm_mirror = self.roles.get(Role::VmMirror);
            self.stack.extend([entry, vm_mirror, args_array]);
            let selector = self.symbol("main:args:");
            if let Some(done) = self.ordinary_send(selector, 2, host)? {
                return Ok(done);
            }
        }
        self.event_loop(host)
    }

    /// Continues a run that answered [`Completion::Waiting`], once the time
    /// it named has come (a host that does not block calls it from a timer).
    pub fn resume(&mut self, host: &mut dyn Host) -> Result<Completion, VmError> {
        if let Some(code) = self.exited {
            return Ok(Completion::Exited(code));
        }
        // Idle: a checkpoint due since an idle callback is taken here.
        if self.checkpoint_due() {
            self.take_checkpoint(host);
        }
        if let Some(done) = self.next_turn(host)? {
            return Ok(done);
        }
        self.event_loop(host)
    }

    /// Runs steps and turns until the run is over, or, for a host that does
    /// not block, until nothing can run before the next timer.
    fn event_loop(&mut self, host: &mut dyn Host) -> Result<Completion, VmError> {
        let has_loop = self.has_loop;
        let mut steps: u64 = 0;
        loop {
            if let Some(limit) = self.step_limit {
                if steps >= limit {
                    return Err(VmError::StepLimitReached);
                }
                steps += 1;
            }
            if self.frames.is_empty() {
                match self.finished_turn.take() {
                    // The event loop: the next turn of some actor.
                    Some(wakeup) => {
                        self.actors[self.current].wakeup = wakeup;
                        if let Some(done) = self.next_turn(host)? {
                            return Ok(done);
                        }
                        continue;
                    }
                    // A restored moment taken in an idle callback: its bottom
                    // frame, the callback boundary, has returned. As at an
                    // idle callback's end (Vm::callback), the answer has no
                    // host to go to, and the actor's loop drains the sends
                    // the callback queued.
                    None if has_loop && self.restored_in_idle_callback => {
                        self.restored_in_idle_callback = false;
                        self.stack.pop();
                        self.actors[self.current].poked = true;
                        if let Some(done) = self.next_turn(host)? {
                            return Ok(done);
                        }
                        continue;
                    }
                    None if has_loop => {
                        return Err(VmError::Malformed("a turn returned without finish:"));
                    }
                    None => {
                        let result = self
                            .stack
                            .pop()
                            .ok_or_else(|| VmError::Malformed("empty stack"))?;
                        return Ok(Completion::Returned(result));
                    }
                }
            }
            // A safepoint: every value the VM holds is in the roots, and no
            // host operation is under way.
            if self.heap.allocation_counter() >= self.safepoint_at || self.heap.pressure {
                if self.heap.under_pressure() {
                    self.relieve_pressure()?;
                }
                if self.gc_due() {
                    self.scheduled_collection(host);
                }
                if self.checkpoint_due() {
                    self.take_checkpoint(host);
                }
                if self.stop_due() {
                    return Err(self.stop_now());
                }
                self.safepoint_at = self.next_safepoint();
            }
            self.interrupt_countdown -= 1;
            if self.interrupt_countdown == 0 {
                self.interrupt_countdown = INTERRUPT_INTERVAL;
                if host.interrupted() {
                    return Err(VmError::Interrupted);
                }
            }
            // The top frame at an entry of a compiled method: the host runs
            // it. (A callback's loop runs it itself: run_callback_frames.)
            if self.jit_threshold > 0
                && self.callback_depth == 0
                && let Some((code, block)) = self.compiled_entry()
            {
                self.jit_base = self.frames.len();
                self.fill_jit_regs();
                return Ok(Completion::Compiled(code, block));
            }
            let next = if self.step_limit.is_none() {
                self.run_simple(host)?
            } else {
                self.step(host)?
            };
            if let Step::Done(done) = next {
                return Ok(done);
            }
        }
    }

    // ----- Heap helpers -----

    fn new_string(&mut self, s: &str) -> Value {
        let class = self.roles.get(Role::StringClass);
        self.heap.allocate(
            class,
            Space::Actor(self.current as u32),
            Body::String(s.as_bytes().to_vec()),
        )
    }

    /// A String of the VM's own (a selector it sends itself, the name an
    /// alien send calls), off the allocation clock: whether and when the VM
    /// makes one depends on its caches, which no program may observe, and
    /// the clock is the program's (Eastasia design, section 3.4).
    fn private_string(&mut self, s: &str) -> Value {
        let clock = self.heap.allocation_counter();
        let v = self.new_string(s);
        self.heap.set_allocation_counter(clock);
        v
    }

    /// A String for a selector the VM sends itself, allocated once.
    fn symbol(&mut self, s: &'static str) -> Value {
        if let Some(&v) = self.symbols.get(s) {
            return v;
        }
        let v = self.private_string(s);
        self.symbols.insert(s, v);
        v
    }

    fn class_of(&self, v: Value) -> Value {
        match self.heap.class(v) {
            Some(c) => c,
            None => self.roles.get(Role::SmallIntegerClass),
        }
    }

    fn superclass(&self, class: Value) -> Result<Option<Value>, VmError> {
        let b = self
            .heap
            .behavior(class)
            .ok_or_else(|| VmError::Malformed("class expected"))?;
        Ok(if b.superclass() == self.nil() {
            None
        } else {
            Some(b.superclass())
        })
    }

    /// The method `selector` defined by `class`'s own mixin, if any.
    fn method_at(&self, class: Value, selector: &[u8]) -> Result<Option<Value>, VmError> {
        let b = self
            .heap
            .behavior(class)
            .ok_or_else(|| VmError::Malformed("class expected"))?;
        let mixin = self
            .heap
            .mixin(b.mixin())
            .ok_or_else(|| VmError::Malformed("mixin expected"))?;
        let methods = self
            .heap
            .array_elements(mixin.methods())
            .ok_or_else(|| VmError::Malformed("method array expected"))?;
        for &m in methods {
            let method = self
                .heap
                .method(m)
                .ok_or_else(|| VmError::Malformed("method expected"))?;
            if self.heap.string_bytes(method.selector()) == Some(selector) {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    fn access(&self, method: Value) -> Access {
        self.heap.method(method).expect("method").header().access
    }

    fn find_application_of(&self, mixin: Value, mut class: Value) -> Result<Value, VmError> {
        loop {
            let b = self
                .heap
                .behavior(class)
                .ok_or_else(|| VmError::MixinApplicationNotFound)?;
            if b.mixin() == mixin {
                return Ok(class);
            }
            class = self
                .superclass(class)?
                .ok_or_else(|| VmError::MixinApplicationNotFound)?;
        }
    }

    /// The number of slots an instance of `class` has: the slot declarations
    /// of every mixin application in its chain.
    fn instance_slot_count(&self, class: Value) -> Result<usize, VmError> {
        let mut total = 0usize;
        let mut c = Some(class);
        let mut guard = 0usize;
        while let Some(k) = c {
            guard += 1;
            if guard > MAX_FRAMES {
                return Err(VmError::Malformed("cyclic superclass chain"));
            }
            let b = self
                .heap
                .behavior(k)
                .ok_or_else(|| VmError::Malformed("class expected"))?;
            let mixin = self
                .heap
                .mixin(b.mixin())
                .ok_or_else(|| VmError::Malformed("mixin expected"))?;
            total += mixin.slot_count() as usize;
            c = self.superclass(k)?;
        }
        Ok(total)
    }

    /// The absolute index of slot `relative` of `method`'s mixin in
    /// `receiver`: the slots of the application's superclasses come first
    /// (the application-qualified slot `(C, j)` of the formal semantics).
    fn slot_index(&self, method: Value, receiver: Value, relative: u32) -> Result<usize, VmError> {
        let mixin = self
            .heap
            .method(method)
            .ok_or_else(|| VmError::Malformed("method expected"))?
            .mixin();
        let application = self.find_application_of(mixin, self.class_of(receiver))?;
        let above = match self.superclass(application)? {
            Some(s) => self.instance_slot_count(s)?,
            None => 0,
        };
        Ok(above + relative as usize)
    }

    fn selector_bytes(&self, selector: Value) -> Result<Vec<u8>, VmError> {
        self.heap
            .string_bytes(selector)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| VmError::Malformed("selector must be a String"))
    }

    // ----- Sends -----

    /// An ordinary send: the receiver is below `n` arguments on the stack.
    fn ordinary_send(
        &mut self,
        selector: Value,
        n: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver = self.stack[self.stack.len() - 1 - n];
        let nil = self.nil();
        self.send(Rule::Ordinary, selector, n, receiver, nil, host)
    }

    /// A send through the lookup cache. For an ordinary send `receiver` is
    /// the one on the stack and `mixin` is unused; for the others they are
    /// the sending frame's receiver and its method's mixin.
    fn send(
        &mut self,
        rule: Rule,
        selector: Value,
        n: usize,
        receiver: Value,
        mixin: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let class = self.class_of(receiver);
        let i = cache_index(class, selector, mixin, rule);
        let target = match self.lookup_cache[i] {
            Some(e)
                if e.class == class
                    && e.selector == selector
                    && e.mixin == mixin
                    && e.rule == rule =>
            {
                if e.dnu {
                    return match e.alien {
                        AlienSend::None | AlienSend::Unasked => self.send_does_not_understand(
                            e.target.method,
                            selector,
                            n,
                            receiver,
                            true,
                            host,
                        ),
                        AlienSend::False => {
                            let len = self.stack.len();
                            self.stack[len - 1] = self.roles.get(Role::False);
                            Ok(None)
                        }
                        AlienSend::Call(name) => {
                            self.alien_call(e.target.method, e.target.header, name, n, host)
                        }
                    };
                }
                e.target
            }
            _ => match self.resolve(rule, selector, receiver, class, mixin)? {
                Some(target) => {
                    self.lookup_cache[i] = Some(CacheEntry {
                        class,
                        selector,
                        mixin,
                        rule,
                        target,
                        dnu: false,
                        alien: AlienSend::None,
                    });
                    target
                }
                // Not found: an ordinary send's #doesNotUnderstand:, cached;
                // the others' by the full lookup.
                None if rule == Rule::Ordinary => {
                    let (alien, method) = match self.alien_send(class, selector, n)? {
                        Some(found) => found,
                        None => (AlienSend::None, self.does_not_understand_method(class)?),
                    };
                    if alien == AlienSend::Unasked {
                        return self
                            .send_does_not_understand(method, selector, n, receiver, true, host);
                    }
                    let header = self.method_header(method)?;
                    self.lookup_cache[i] = Some(CacheEntry {
                        class,
                        selector,
                        mixin,
                        rule,
                        target: Target {
                            method,
                            header,
                            receiver: TargetReceiver::Present,
                            slot: None,
                        },
                        dnu: true,
                        alien,
                    });
                    // Now a hit.
                    return self.send(rule, selector, n, receiver, mixin, host);
                }
                None => return self.uncached_send(rule, selector, n, receiver, mixin, host),
            },
        };
        match target.receiver {
            TargetReceiver::Present => {}
            TargetReceiver::Frame => self.insert_receiver(receiver, n),
            TargetReceiver::Fixed(r) => self.insert_receiver(r, n),
        }
        self.activate_with(target.method, target.header, n, host, target.slot)
    }

    /// What a send runs, as [`Vm::uncached_send`] finds it, or `None` when
    /// that would be a #doesNotUnderstand:.
    fn resolve(
        &self,
        rule: Rule,
        selector: Value,
        receiver: Value,
        class: Value,
        mixin: Value,
    ) -> Result<Option<Target>, VmError> {
        let sel = self
            .heap
            .string_bytes(selector)
            .ok_or_else(|| VmError::Malformed("selector must be a String"))?;
        let found = match rule {
            Rule::Ordinary => self
                .lookup_ordinary(class, sel)?
                .map(|m| (m, TargetReceiver::Present, receiver)),
            Rule::SelfSend => self
                .lookup_lexical(class, mixin, sel)?
                .map(|m| (m, TargetReceiver::Frame, receiver)),
            Rule::Super => {
                let application = self.find_application_of(mixin, class)?;
                match self.superclass(application)? {
                    Some(start) => self
                        .lookup_protected(start, sel)?
                        .map(|m| (m, TargetReceiver::Frame, receiver)),
                    None => None,
                }
            }
            Rule::ImplicitReceiver => {
                let mut candidate_receiver = receiver;
                let mut candidate_mixin = mixin;
                let mut depth = 0usize;
                let mut found = None;
                loop {
                    let candidate_class = self.class_of(candidate_receiver);
                    let application = self.find_application_of(candidate_mixin, candidate_class)?;
                    if self.method_at(application, sel)?.is_some() {
                        let how = if depth == 0 {
                            TargetReceiver::Frame
                        } else {
                            TargetReceiver::Fixed(candidate_receiver)
                        };
                        found = Some(
                            self.lookup_lexical(candidate_class, candidate_mixin, sel)?
                                .map(|m| (m, how, candidate_receiver)),
                        );
                        break;
                    }
                    let enclosing = self
                        .heap
                        .mixin(candidate_mixin)
                        .ok_or_else(|| VmError::Malformed("mixin expected"))?
                        .enclosing_mixin();
                    if enclosing == self.nil() {
                        break;
                    }
                    candidate_mixin = enclosing;
                    candidate_receiver = self
                        .heap
                        .behavior(application)
                        .expect("class")
                        .enclosing_object();
                    depth += 1;
                }
                match found {
                    Some(f) => f,
                    None => self
                        .lookup_protected(class, sel)?
                        .map(|m| (m, TargetReceiver::Frame, receiver)),
                }
            }
            Rule::Outer(depth) => {
                let (r, m) = self.enclosing_at(receiver, mixin, depth)?;
                let how = if depth == 0 {
                    TargetReceiver::Frame
                } else {
                    TargetReceiver::Fixed(r)
                };
                self.lookup_lexical(self.class_of(r), m, sel)?
                    .map(|method| (method, how, r))
            }
        };
        let Some((method, how, target_receiver)) = found else {
            return Ok(None);
        };
        let header = self.method_header(method)?;
        // An accessor's slot index, if it has one; if not, activation
        // reports the error.
        let slot = match header.kind {
            MethodKind::Getter | MethodKind::Setter => {
                self.slot_index(method, target_receiver, header.slot).ok()
            }
            _ => None,
        };
        Ok(Some(Target {
            method,
            header,
            receiver: how,
            slot,
        }))
    }

    fn method_header(&self, method: Value) -> Result<MethodHeader, VmError> {
        Ok(self
            .heap
            .method(method)
            .ok_or_else(|| VmError::Malformed("method expected"))?
            .header())
    }

    /// The method an ordinary send of `sel` to an instance of `class` runs:
    /// the first public one up the chain. A protected one, or none, is a
    /// #doesNotUnderstand:; a private one is passed over.
    fn lookup_ordinary(&self, class: Value, sel: &[u8]) -> Result<Option<Value>, VmError> {
        let mut c = Some(class);
        while let Some(k) = c {
            if let Some(m) = self.method_at(k, sel)? {
                match self.access(m) {
                    Access::Public => return Ok(Some(m)),
                    Access::Protected => return Ok(None),
                    Access::Private => {}
                }
            }
            c = self.superclass(k)?;
        }
        Ok(None)
    }

    /// The first method `sel` that is not private, from `start` up.
    fn lookup_protected(&self, start: Value, sel: &[u8]) -> Result<Option<Value>, VmError> {
        let mut c = Some(start);
        while let Some(k) = c {
            if let Some(m) = self.method_at(k, sel)?
                && self.access(m) != Access::Private
            {
                return Ok(Some(m));
            }
            c = self.superclass(k)?;
        }
        Ok(None)
    }

    /// A lexical send's method: the private `sel` of `mixin`'s application
    /// in `class`, or else the protected lookup from `class`.
    fn lookup_lexical(
        &self,
        class: Value,
        mixin: Value,
        sel: &[u8],
    ) -> Result<Option<Value>, VmError> {
        let application = self.find_application_of(mixin, class)?;
        if let Some(m) = self.method_at(application, sel)?
            && self.access(m) == Access::Private
        {
            return Ok(Some(m));
        }
        self.lookup_protected(class, sel)
    }

    /// The object and mixin `depth` levels out from `receiver` in `mixin`.
    fn enclosing_at(
        &self,
        mut receiver: Value,
        mut mixin: Value,
        depth: usize,
    ) -> Result<(Value, Value), VmError> {
        for _ in 0..depth {
            let application = self.find_application_of(mixin, self.class_of(receiver))?;
            receiver = self
                .heap
                .behavior(application)
                .expect("class")
                .enclosing_object();
            mixin = self
                .heap
                .mixin(mixin)
                .ok_or_else(|| VmError::Malformed("mixin expected"))?
                .enclosing_mixin();
        }
        Ok((receiver, mixin))
    }

    /// A send by the full lookup: every rule, #doesNotUnderstand: included.
    fn uncached_send(
        &mut self,
        rule: Rule,
        selector: Value,
        n: usize,
        receiver: Value,
        mixin: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        match rule {
            Rule::Ordinary => self.ordinary_send_uncached(selector, n, receiver, host),
            Rule::SelfSend => self.lexical_send(selector, n, receiver, mixin, host),
            Rule::Super => {
                let class = self.class_of(receiver);
                let application = self.find_application_of(mixin, class)?;
                match self.superclass(application)? {
                    Some(start) => self.protected_send(selector, n, receiver, start, host),
                    None => {
                        self.does_not_understand(selector, n, receiver, application, false, host)
                    }
                }
            }
            Rule::ImplicitReceiver => {
                let sel = self.selector_bytes(selector)?;
                let mut candidate_receiver = receiver;
                let mut candidate_mixin = mixin;
                loop {
                    let application = self
                        .find_application_of(candidate_mixin, self.class_of(candidate_receiver))?;
                    if self.method_at(application, &sel)?.is_some() {
                        return self.lexical_send(
                            selector,
                            n,
                            candidate_receiver,
                            candidate_mixin,
                            host,
                        );
                    }
                    let enclosing = self
                        .heap
                        .mixin(candidate_mixin)
                        .ok_or_else(|| VmError::Malformed("mixin expected"))?
                        .enclosing_mixin();
                    if enclosing == self.nil() {
                        break;
                    }
                    candidate_mixin = enclosing;
                    candidate_receiver = self
                        .heap
                        .behavior(application)
                        .expect("class")
                        .enclosing_object();
                }
                let class = self.class_of(receiver);
                self.protected_send(selector, n, receiver, class, host)
            }
            Rule::Outer(depth) => {
                let (r, m) = self.enclosing_at(receiver, mixin, depth)?;
                self.lexical_send(selector, n, r, m, host)
            }
        }
    }

    fn ordinary_send_uncached(
        &mut self,
        selector: Value,
        n: usize,
        receiver: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver_class = self.class_of(receiver);
        let sel = self.selector_bytes(selector)?;
        let mut class = Some(receiver_class);
        while let Some(c) = class {
            if let Some(m) = self.method_at(c, &sel)? {
                match self.access(m) {
                    Access::Public => return self.activate(m, n, host),
                    Access::Protected => {
                        return self.does_not_understand(
                            selector,
                            n,
                            receiver,
                            receiver_class,
                            true,
                            host,
                        );
                    }
                    Access::Private => {}
                }
            }
            class = self.superclass(c)?;
        }
        self.does_not_understand(selector, n, receiver, receiver_class, true, host)
    }

    /// Inserts an absent receiver below the top `n` arguments.
    fn insert_receiver(&mut self, receiver: Value, n: usize) {
        // By hand: `Vec::insert` is a call to memmove, and `n` is small.
        self.stack.push(receiver);
        let top = self.stack.len() - 1;
        for i in (top - n..top).rev() {
            self.stack[i + 1] = self.stack[i];
        }
        self.stack[top - n] = receiver;
    }

    fn lexical_send(
        &mut self,
        selector: Value,
        n: usize,
        receiver: Value,
        mixin: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver_class = self.class_of(receiver);
        let application = self.find_application_of(mixin, receiver_class)?;
        let sel = self.selector_bytes(selector)?;
        if let Some(m) = self.method_at(application, &sel)?
            && self.access(m) == Access::Private
        {
            self.insert_receiver(receiver, n);
            return self.activate(m, n, host);
        }
        self.protected_send(selector, n, receiver, receiver_class, host)
    }

    fn protected_send(
        &mut self,
        selector: Value,
        n: usize,
        receiver: Value,
        start: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let sel = self.selector_bytes(selector)?;
        let mut class = Some(start);
        while let Some(c) = class {
            if let Some(m) = self.method_at(c, &sel)?
                && self.access(m) != Access::Private
            {
                self.insert_receiver(receiver, n);
                return self.activate(m, n, host);
            }
            class = self.superclass(c)?;
        }
        self.does_not_understand(selector, n, receiver, start, false, host)
    }

    fn does_not_understand(
        &mut self,
        selector: Value,
        n: usize,
        receiver: Value,
        lookup_class: Value,
        present_receiver: bool,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let method = self.does_not_understand_method(lookup_class)?;
        self.send_does_not_understand(method, selector, n, receiver, present_receiver, host)
    }

    /// For a not-understood ordinary send of `selector` with `n` arguments to
    /// an instance of `class`: when `class` is the Alien class, what its
    /// #doesNotUnderstand: would do (see [`AlienSend`]), with the
    /// `perform:withArguments:` method it would send (a call's target), or
    /// `Unasked` with the #doesNotUnderstand: method while the kernel has
    /// not asked the host; `None` where the method itself must run.
    fn alien_send(
        &mut self,
        class: Value,
        selector: Value,
        n: usize,
    ) -> Result<Option<(AlienSend, Value)>, VmError> {
        let alien_class = self.roles.get(Role::AlienClass);
        if class != alien_class || alien_class == self.nil() {
            return Ok(None);
        }
        // The kernel forwards by first keyword on a host it knows to name
        // methods so, and by whole selector on one it knows to name them by
        // whole selectors (hostNamesMethodsFully, Eastasia's FFI design,
        // sections 3 and 10.6); until it knows, its method runs and asks.
        let mut whole = false;
        if let Some((kernel, i)) = self.host_names_slot() {
            let answer = self.heap.regular_slots(kernel).expect("slots")[i];
            if answer == self.roles.get(Role::True) {
                whole = true;
            } else if answer != self.roles.get(Role::False) {
                return Ok(Some((
                    AlienSend::Unasked,
                    self.does_not_understand_method(class)?,
                )));
            }
        }
        let Some(perform) = self.lookup_ordinary(class, b"perform:withArguments:")? else {
            return Ok(None);
        };
        let sel = self.selector_bytes(selector)?;
        if n == 0 && sel.starts_with(b"isKindOf") {
            return Ok(Some((AlienSend::False, perform)));
        }
        if n == 0 && sel == b"isDead" {
            return Ok(None);
        }
        if whole {
            return Ok(Some((AlienSend::Call(selector), perform)));
        }
        let first = match sel.iter().position(|&b| b == b':') {
            None => &sel[..],
            Some(k) => &sel[..k],
        };
        if first == b"new" {
            return Ok(None);
        }
        let name = if first.len() == sel.len() {
            selector
        } else {
            let first = String::from(
                core::str::from_utf8(first)
                    .map_err(|_| VmError::Malformed("a selector must be UTF-8"))?,
            );
            self.private_string(&first)
        };
        Ok(Some((AlienSend::Call(name), perform)))
    }

    /// An alien send as `Alien>>doesNotUnderstand:` makes it: `perform:
    /// name withArguments:` (the method `perform`, its header `header`) the
    /// `n` arguments on the stack, in an Array, to the receiver below them.
    fn alien_call(
        &mut self,
        perform: Value,
        header: MethodHeader,
        name: Value,
        n: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let args = self.stack.split_off(self.stack.len() - n);
        let array_class = self.roles.get(Role::ArrayClass);
        let arguments =
            self.heap
                .allocate_array(array_class, Space::Actor(self.current as u32), &args);
        self.stack.push(name);
        self.stack.push(arguments);
        self.activate_with(perform, header, 2, host, None)
    }

    /// The #doesNotUnderstand: method found from `lookup_class` up.
    fn does_not_understand_method(&self, lookup_class: Value) -> Result<Value, VmError> {
        let dnu_selector = self.roles.get(Role::DoesNotUnderstandSelector);
        let dnu = self.selector_bytes(dnu_selector)?;
        let mut class = Some(lookup_class);
        while let Some(c) = class {
            if let Some(m) = self.method_at(c, &dnu)? {
                return Ok(m);
            }
            class = self.superclass(c)?;
        }
        Err(VmError::RecursiveDoesNotUnderstand)
    }

    /// Sends #doesNotUnderstand: (`method`) with a message of `selector` and
    /// the `n` arguments on the stack to `receiver` (on the stack below them
    /// if `present_receiver`).
    fn send_does_not_understand(
        &mut self,
        method: Value,
        selector: Value,
        n: usize,
        receiver: Value,
        present_receiver: bool,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let args = self.stack.split_off(self.stack.len() - n);
        let array_class = self.roles.get(Role::ArrayClass);
        let arguments = self.heap.allocate(
            array_class,
            Space::Actor(self.current as u32),
            Body::Array(args),
        );
        let message_class = self.roles.get(Role::MessageClass);
        let message = self.heap.allocate(
            message_class,
            Space::Actor(self.current as u32),
            Body::Regular(alloc::vec![selector, arguments]),
        );
        if !present_receiver {
            self.stack.push(receiver);
        }
        self.stack.push(message);
        self.activate(method, 1, host)
    }

    /// Runs `method` with the receiver and `n` arguments on top of the stack.
    fn activate(
        &mut self,
        method: Value,
        n: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        self.activate_at(method, n, host, None)
    }

    /// [`Vm::activate`], given an accessor's slot index if it is known.
    fn activate_at(
        &mut self,
        method: Value,
        n: usize,
        host: &mut dyn Host,
        slot: Option<usize>,
    ) -> Result<Option<Completion>, VmError> {
        let header = self.method_header(method)?;
        self.activate_with(method, header, n, host, slot)
    }

    /// [`Vm::activate_at`], given the method's header.
    fn activate_with(
        &mut self,
        method: Value,
        header: MethodHeader,
        n: usize,
        host: &mut dyn Host,
        slot: Option<usize>,
    ) -> Result<Option<Completion>, VmError> {
        let base = self.stack.len() - 1 - n;
        match header.kind {
            MethodKind::Native => {
                let native = Native::from_id(header.native)
                    .filter(|nat| nat.arity() == n)
                    .ok_or_else(|| VmError::BadNative(header.native))?;
                self.run_native(native, base, n, host)
            }
            MethodKind::Getter => {
                let receiver = self.stack[base];
                let index = match slot {
                    Some(i) => i,
                    None => self.slot_index(method, receiver, header.slot)?,
                };
                // A contract object (class, metaclass, mixin, method) answers
                // its contract field at that position, as `vm slotOf:at:` does.
                let value = match self.heap.regular_slots(receiver) {
                    Some(slots) => slots.get(index).copied(),
                    None => natives::readable_fields(&self.heap, receiver)
                        .and_then(|f| f.get(index).copied()),
                }
                .ok_or_else(|| self.bad_slot_access(method, receiver))?;
                self.stack.truncate(base);
                self.stack.push(value);
                Ok(None)
            }
            MethodKind::Setter => {
                let receiver = self.stack[base];
                let value = self.stack[base + 1];
                let index = match slot {
                    Some(i) => i,
                    None => self.slot_index(method, receiver, header.slot)?,
                };
                // A frozen object is never written; a value only by its init
                // setters, and only with values (design doc section 5).
                let flags = self.heap.flags(receiver);
                let refusal = if flags & FROZEN != 0 {
                    Some(Reason::WrongKind(0))
                } else if flags & VALUE != 0 && !self.is_value(value) {
                    Some(Reason::WrongKind(1))
                } else {
                    None
                };
                if let Some(reason) = refusal {
                    let failure = self.new_failure(
                        Native::SlotStore,
                        receiver,
                        alloc::vec![value],
                        reason,
                        host,
                    );
                    self.stack.truncate(base);
                    self.stack.push(failure);
                    let signal = self.symbol("signal");
                    return self.ordinary_send(signal, 0, host);
                }
                if !self.store_slot(receiver, index, value) {
                    return Err(self.bad_slot_access(method, receiver));
                }
                self.stack.truncate(base + 1);
                Ok(None)
            }
            MethodKind::ReturnSelf => {
                self.stack.truncate(base + 1);
                Ok(None)
            }
            MethodKind::Ordinary => {
                if self.frames.len() >= MAX_FRAMES {
                    return Err(self.stack_exhausted());
                }
                let receiver = self.stack[base];
                let lp = self.stack.len();
                let nil = self.nil();
                self.stack
                    .extend(core::iter::repeat_n(nil, header.local_count as usize));
                let serial = self.take_serial();
                let (literals, mixin) = {
                    let m = self.heap.method(method).expect("method");
                    (m.literals(), m.mixin())
                };
                self.frames.push(Frame {
                    serial,
                    method,
                    code: 0,
                    literals,
                    mixin,
                    receiver,
                    bp: base,
                    arg_count: n,
                    lp,
                    ip: 0,
                    activation: OptValue::NONE,
                    closure: OptValue::NONE,
                });
                if self.stop_rule.is_some() {
                    self.stop_at_activation(method)?;
                }
                if self.jit_threshold > 0 {
                    self.tier_up(method, host);
                }
                Ok(None)
            }
        }
    }

    fn run_native(
        &mut self,
        native: Native,
        base: usize,
        n: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver = self.stack[base];
        if native == Native::MethodBytecodePut {
            self.pin_code_of(receiver);
        }
        let outcome = {
            let mut ctx = NativeContext {
                heap: &mut self.heap,
                roles: &self.roles,
                host,
                clock: &mut self.clock,
                space: Space::Actor(self.current as u32),
            };
            natives::invoke(
                native,
                receiver,
                &self.stack[base + 1..base + 1 + n],
                &mut ctx,
            )
        };
        if native == Native::MethodHeaderPut {
            self.flush_lookup_cache();
        }
        // Rule Native-Answer, the common case, without copying the arguments.
        if let Outcome::Answer(v) = outcome {
            self.stack.truncate(base);
            self.stack.push(v);
            return Ok(None);
        }
        // A closure's `value`: the closure and its arguments are already in
        // place on the stack.
        if let Outcome::ActivateReceiver = outcome {
            self.activate_closure(receiver, n)?;
            self.tier_up_closure(host);
            return Ok(None);
        }
        let args: Vec<Value> = self.stack[base + 1..base + 1 + n].to_vec();
        self.stack.truncate(base);
        let outcome = match outcome {
            Outcome::Frame(op) => self.frame_native(op, receiver, &args),
            other => other,
        };
        match outcome {
            // Rule Native-Answer.
            Outcome::Answer(v) => {
                self.stack.push(v);
                Ok(None)
            }
            // Rule Native-Tail: an ordinary send in the caller's frame.
            Outcome::TailSend {
                receiver,
                selector,
                args,
            } => {
                let count = args.len();
                self.stack.push(receiver);
                self.stack.extend(args);
                let selector = self.symbol(selector);
                self.ordinary_send(selector, count, host)
            }
            // Rule Native-Fail: allocate the failure exception and send it
            // #signal; its answer is the send's answer.
            Outcome::Fail(reason) => self.native_failure(native, receiver, args, reason, host),
            Outcome::Exit(code) => Ok(Some(Completion::Exited(code))),
            Outcome::Frame(_) => unreachable!("frame natives are resolved above"),
            Outcome::ActivateReceiver => unreachable!("closure activation is handled above"),
            Outcome::Spawn(mixin) => {
                // The semantics' create-actor: a fresh actor whose heap has
                // the new class, applying the mixin to Object with a nil
                // enclosing object; the answer is a far reference to it.
                let template = self.roles.get(Role::PlatformTemplate);
                let object = self.roles.get(Role::ObjectClass);
                if template == self.nil() || object == self.nil() {
                    let failure =
                        self.new_failure(native, receiver, args, Reason::Unsupported, host);
                    self.stack.push(failure);
                    let signal = self.symbol("signal");
                    return self.ordinary_send(signal, 0, host);
                }
                let id = self.actors.len() as u32;
                let nil = self.nil();
                let applied = {
                    let mut ctx = NativeContext {
                        heap: &mut self.heap,
                        roles: &self.roles,
                        host,
                        clock: &mut self.clock,
                        space: Space::Actor(id),
                    };
                    natives::apply_mixin(mixin, object, nil, &mut ctx)
                };
                let class = match applied {
                    Outcome::Answer(class) => class,
                    Outcome::Fail(reason) => {
                        let failure = self.new_failure(native, receiver, args, reason, host);
                        self.stack.push(failure);
                        let signal = self.symbol("signal");
                        return self.ordinary_send(signal, 0, host);
                    }
                    _ => unreachable!("applyMixin answers or fails"),
                };
                let message_loop = self.heap.clone_graph(template, Space::Actor(id));
                self.actors.push(Actor {
                    message_loop,
                    mailbox: VecDeque::new(),
                    wakeup: 0,
                    poked: false,
                });
                let far_class = self.roles.get(Role::FarReferenceClass);
                let r = self.heap.allocate(
                    far_class,
                    Space::Actor(self.current as u32),
                    Body::FarRef {
                        actor: id,
                        target: class,
                    },
                );
                self.heap.add_flags(r, VALUE);
                self.stack.push(r);
                Ok(None)
            }
            Outcome::NewActor => {
                // A new actor runs a clone of the platform template.
                let template = self.roles.get(Role::PlatformTemplate);
                if template == self.nil() {
                    let failure =
                        self.new_failure(native, receiver, args, Reason::Unsupported, host);
                    self.stack.push(failure);
                    let signal = self.symbol("signal");
                    return self.ordinary_send(signal, 0, host);
                }
                let id = self.actors.len();
                let message_loop = self.heap.clone_graph(template, Space::Actor(id as u32));
                self.actors.push(Actor {
                    message_loop,
                    mailbox: VecDeque::new(),
                    wakeup: 0,
                    poked: false,
                });
                let class = self.roles.get(Role::FarReferenceClass);
                let nil = self.nil();
                let handle = self.heap.allocate(
                    class,
                    Space::Actor(self.current as u32),
                    Body::FarRef {
                        actor: id as u32,
                        target: nil,
                    },
                );
                self.heap.add_flags(handle, VALUE);
                self.stack.push(handle);
                Ok(None)
            }
            Outcome::Post {
                packet,
                far_reference,
            } => {
                let Some((actor, _)) = self.heap.far_ref(far_reference) else {
                    unreachable!("checked by the native")
                };
                let to = actor as usize;
                if to >= self.actors.len() {
                    return Err(VmError::Malformed("a far reference to no actor"));
                }
                let elements = self.heap.array_elements(packet).expect("checked").to_vec();
                let from = self.current;
                let translated: Vec<Value> = elements
                    .into_iter()
                    .map(|v| self.remote_representation(v, from, to))
                    .collect();
                let array_class = self.roles.get(Role::ArrayClass);
                let copy = self.heap.allocate(
                    array_class,
                    Space::Actor(to as u32),
                    Body::Array(translated),
                );
                self.actors[to].mailbox.push_back(copy);
                let nil = self.nil();
                self.stack.push(nil);
                Ok(None)
            }
            Outcome::CurrentMessageLoop => {
                let message_loop = self.actors[self.current].message_loop;
                self.stack.push(message_loop);
                Ok(None)
            }
            Outcome::HostCall {
                op,
                receiver: r,
                args: arguments,
                answer,
            } => {
                let mut host_args = Vec::with_capacity(arguments.len());
                for (v, index) in arguments {
                    match self.marshal_out(v, index) {
                        Ok(h) => host_args.push(h),
                        Err(reason) => {
                            return self.native_failure(native, receiver, args, reason, host);
                        }
                    }
                }
                // Roots while the host runs: a callback may collect, moving
                // them; they come back forwarded.
                let mark = self.in_flight.len();
                self.in_flight.push(receiver);
                self.in_flight.extend(args.iter().copied());
                self.in_flight.extend(answer);
                let result = host.host_operation(op, r, &host_args, self);
                let held = self.in_flight.split_off(mark);
                let receiver = held[0];
                let args = held[1..1 + args.len()].to_vec();
                let answer = answer.map(|_| held[held.len() - 1]);
                // A callback within the operation exited: the run ends
                // here, whatever the operation answered.
                if let Some(code) = self.exited {
                    return Ok(Some(Completion::Exited(code)));
                }
                match result {
                    Ok(v) => {
                        let v = match answer {
                            Some(a) => a,
                            None => self.marshal_in(v, Space::Actor(self.current as u32)),
                        };
                        self.stack.push(v);
                        Ok(None)
                    }
                    Err(e) => {
                        let reason = match e {
                            HostError::Unsupported => Reason::Unsupported,
                            HostError::Dead => Reason::Dead,
                            HostError::Raised(message) => Reason::Host(self.new_string(&message)),
                        };
                        self.native_failure(native, receiver, args, reason, host)
                    }
                }
            }
            Outcome::Settle {
                record,
                state,
                value,
            } => {
                let settled = self.settle(record, state, value);
                let answer = self
                    .roles
                    .get(if settled { Role::True } else { Role::False });
                self.stack.push(answer);
                Ok(None)
            }
            Outcome::PromiseSend { record, message } => {
                let elements = self.heap.array_elements(message).expect("checked").to_vec();
                let current = self.current;
                let mut entry = Vec::with_capacity(elements.len() + 1);
                entry.push(Value::small_integer(current as i64).expect("small"));
                for v in elements {
                    let n = self.neutral(v);
                    entry.push(n);
                }
                let array_class = self.roles.get(Role::ArrayClass);
                let entry = self.heap.allocate(
                    array_class,
                    Space::Actor(current as u32),
                    Body::Array(entry),
                );
                let last = natives::last_promise(&self.heap, record);
                let Some(p) = self.heap.promise(last) else {
                    unreachable!("a chain of promise records ends in one")
                };
                let (state, value) = (p.state(), p.value());
                if state == PromiseRecord::PENDING {
                    let array_class = self.roles.get(Role::ArrayClass);
                    self.heap.push_promise_queue(last, &[entry], array_class);
                } else {
                    self.deliver(entry, state, value);
                }
                let nil = self.nil();
                self.stack.push(nil);
                Ok(None)
            }
            Outcome::AddWaiter { record, waiter } => {
                let last = natives::last_promise(&self.heap, record);
                let current = self.current as u32;
                let class = self.roles.get(Role::FarReferenceClass);
                let far = self.heap.allocate(
                    class,
                    Space::Actor(current),
                    Body::FarRef {
                        actor: current,
                        target: waiter,
                    },
                );
                self.heap.add_flags(far, VALUE);
                let Some(p) = self.heap.promise(last) else {
                    unreachable!("a chain of promise records ends in one")
                };
                let (state, value) = (p.state(), p.value());
                if state == PromiseRecord::PENDING {
                    let array_class = self.roles.get(Role::ArrayClass);
                    self.heap.push_promise_waiter(last, far, array_class);
                } else {
                    self.notify(far, state, value);
                }
                let nil = self.nil();
                self.stack.push(nil);
                Ok(None)
            }
            Outcome::FinishTurn(wakeup) => {
                // The turn's frames leave the stack; the event loop takes
                // over. If something holds an activation of the turn (a
                // debugger's broken thread, from the handler of last resort),
                // the frames become a stack image of detached activations,
                // as psoup's heap activations outlive their turn (decided
                // 2026-11-18: the actor carries on; M6 design section 9).
                // Otherwise they die.
                if self.frames.iter().any(|f| f.activation.is_some()) {
                    self.detach_all_frames();
                } else {
                    let frames = core::mem::take(&mut self.frames);
                    for f in &frames {
                        self.retire(f);
                    }
                }
                self.stack.clear();
                self.finished_turn = Some(wakeup);
                Ok(None)
            }
            Outcome::ContinueAt { activation, value } => {
                match self.continue_at(activation, value) {
                    Ok(()) => Ok(None),
                    Err(reason) => self.native_failure(native, receiver, args, reason, host),
                }
            }
            Outcome::ResumeActivation(top) => match self.resume_activation(top) {
                Ok(()) => Ok(None),
                Err(reason) => self.native_failure(native, receiver, args, reason, host),
            },
            Outcome::RunNative {
                method,
                receiver: r,
                arguments,
            } => match self.run_native_for_simulator(method, r, arguments, host) {
                Ok(v) => {
                    self.stack.push(v);
                    Ok(None)
                }
                Err(reason) => self.native_failure(native, receiver, args, reason, host),
            },
            Outcome::SaveImage(name) => {
                self.save_pending = Some(name);
                self.checkpoint_pending = true;
                self.safepoint_at = 0;
                self.stack.push(receiver);
                Ok(None)
            }
            Outcome::CheckpointNow => {
                self.checkpoint_pending = true;
                self.safepoint_at = 0;
                let nil = self.nil();
                self.stack.push(nil);
                Ok(None)
            }
            Outcome::CheckpointPolicy(n) => {
                self.set_checkpoint_policy(n);
                self.stack.push(receiver);
                Ok(None)
            }
            Outcome::ProgramVersion => {
                let v = Value::small_integer(self.program_version as i64).expect("small");
                self.stack.push(v);
                Ok(None)
            }
            Outcome::Commit(change_set) => match self.commit(change_set) {
                Ok(()) => {
                    let v = Value::small_integer(self.program_version as i64).expect("small");
                    self.stack.push(v);
                    Ok(None)
                }
                Err(index) => {
                    self.native_failure(native, receiver, args, Reason::WrongKind(index), host)
                }
            },
            Outcome::ClassQuery { target, by_mixin } => {
                let found: Vec<Value> = self
                    .reachable_classes(Some(target))
                    .into_iter()
                    .filter(|&v| {
                        self.heap.behavior(v).is_some_and(|b| {
                            if by_mixin {
                                b.mixin() == target
                            } else {
                                b.superclass() == target
                            }
                        })
                    })
                    .collect();
                let array_class = self.roles.get(Role::ArrayClass);
                let answer = self.heap.allocate(
                    array_class,
                    Space::Actor(self.current as u32),
                    Body::Array(found),
                );
                self.stack.push(answer);
                Ok(None)
            }
            Outcome::AllClasses => {
                let found = self.reachable_classes(None);
                let array_class = self.roles.get(Role::ArrayClass);
                let answer = self.heap.allocate(
                    array_class,
                    Space::Actor(self.current as u32),
                    Body::Array(found),
                );
                self.stack.push(answer);
                Ok(None)
            }
            Outcome::Reclassify(object, class) => match self.reclassify(object, class) {
                Ok(now) => {
                    self.stack.push(now);
                    Ok(None)
                }
                Err(index) => {
                    self.native_failure(native, receiver, args, Reason::WrongKind(index), host)
                }
            },
            Outcome::ReleaseExpat(object) => {
                let released = self.release_expat(object);
                let answer = self
                    .roles
                    .get(if released { Role::True } else { Role::False });
                self.stack.push(answer);
                Ok(None)
            }
            Outcome::AllInstances(class) => {
                // The walk reaches what only the host holds through expats,
                // so the host must hold all of it strongly again (expat
                // lifetime design, section 5.4).
                if self.host_held_reported {
                    host.host_held(&[]);
                    self.host_held_reported = false;
                }
                // Only the instances the roots strongly reach, in the
                // canonical order (Eastasia design, section 3.3): the
                // order a walk from the roots reaches them, which the
                // object graph determines, whatever the VM. No collection:
                // the answer does not depend on what a collector has
                // cleared.
                let instances: Vec<Value> = self
                    .heap
                    .canonical_order(&self.roots(), true)
                    .into_iter()
                    .filter(|&v| self.heap.class(v) == Some(class))
                    .collect();
                let array_class = self.roles.get(Role::ArrayClass);
                let answer = self.heap.allocate(
                    array_class,
                    Space::Actor(self.current as u32),
                    Body::Array(instances),
                );
                self.stack.push(answer);
                Ok(None)
            }
            Outcome::Collect => {
                // A safepoint, and a clearing point: the receiver is back
                // on the stack first.
                self.stack.push(receiver);
                self.clearing_point(true, host);
                Ok(None)
            }
            Outcome::Snapshot => match self.snapshot_writer {
                Some(write) => {
                    let (heap, roles) = self.snapshot_heap();
                    let bytes = write(&heap, &roles, None);
                    let class = self.roles.get(Role::ByteArrayClass);
                    let v = self.heap.allocate(
                        class,
                        Space::Actor(self.current as u32),
                        Body::Bytes(bytes),
                    );
                    self.stack.push(v);
                    Ok(None)
                }
                None => {
                    let failure =
                        self.new_failure(native, receiver, args, Reason::Unsupported, host);
                    self.stack.push(failure);
                    let signal = self.symbol("signal");
                    self.ordinary_send(signal, 0, host)
                }
            },
            Outcome::GenesisImage {
                root,
                pairs,
                keep_sources,
            } => match self.snapshot_writer {
                Some(write) => {
                    let (heap, roles) = self.genesis_heap(root, &pairs, keep_sources);
                    let bytes = write(&heap, &roles, None);
                    let class = self.roles.get(Role::ByteArrayClass);
                    let v = self.heap.allocate(
                        class,
                        Space::Actor(self.current as u32),
                        Body::Bytes(bytes),
                    );
                    self.stack.push(v);
                    Ok(None)
                }
                None => {
                    let failure =
                        self.new_failure(native, receiver, args, Reason::Unsupported, host);
                    self.stack.push(failure);
                    let signal = self.symbol("signal");
                    self.ordinary_send(signal, 0, host)
                }
            },
            Outcome::SetRole { role, value } => {
                self.roles.set(role, value);
                self.stack.push(receiver);
                Ok(None)
            }
            Outcome::Perform {
                receiver,
                selector,
                args,
            } => {
                let count = args.len();
                self.stack.push(receiver);
                self.stack.extend(args);
                self.ordinary_send(selector, count, host)
            }
            Outcome::RunMethod {
                method,
                receiver: target,
                args: arguments,
            } => {
                // Its super and lexical sends look for its mixin's
                // application in the receiver's class chain: there must be
                // one.
                let mixin = self
                    .heap
                    .method(method)
                    .ok_or_else(|| VmError::Malformed("method expected"))?
                    .mixin();
                let class = self.class_of(target);
                if self.find_application_of(mixin, class).is_err() {
                    return self.native_failure(native, receiver, args, Reason::WrongKind(2), host);
                }
                let count = arguments.len();
                self.stack.push(target);
                self.stack.extend(arguments);
                self.activate(method, count, host)
            }
            Outcome::ActivateClosure { closure, args } => {
                self.stack.push(closure);
                let n = args.len();
                self.stack.extend(args);
                self.activate_closure(closure, n)?;
                self.tier_up_closure(host);
                Ok(None)
            }
        }
    }

    /// Pushes a frame running `closure`, which is on the stack below its `n`
    /// arguments. Its method and receiver are its defining activation's; its
    /// copied values become its first locals.
    fn activate_closure(&mut self, closure: Value, n: usize) -> Result<(), VmError> {
        if self.frames.len() >= MAX_FRAMES {
            return Err(self.stack_exhausted());
        }
        let c = self
            .heap
            .closure(closure)
            .ok_or_else(|| VmError::Malformed("closure expected"))?;
        let defining = self
            .heap
            .activation(c.defining())
            .ok_or_else(|| VmError::Malformed("activation expected"))?;
        let (method, receiver) = (defining.method(), defining.receiver());
        let (code, literals, mixin) = {
            let m = self
                .heap
                .method(method)
                .ok_or_else(|| VmError::Malformed("method expected"))?;
            (m.bytecode().len(), m.literals(), m.mixin())
        };
        if c.initial_ip() as usize >= code {
            return Err(VmError::Malformed("closure body outside its method"));
        }
        let base = self.stack.len() - 1 - n;
        let lp = self.stack.len();
        self.stack.extend(c.copied().iter().copied());
        let ip = c.initial_ip() as usize;
        let serial = self.take_serial();
        self.frames.push(Frame {
            serial,
            method,
            code: 0,
            literals,
            mixin,
            receiver,
            bp: base,
            arg_count: n,
            lp,
            ip,
            activation: OptValue::NONE,
            closure: Some(closure).into(),
        });
        Ok(())
    }

    /// The activation handle of frame `index`, created on first request.
    fn ensure_activation(&mut self, index: usize) -> Value {
        if let Some(a) = self.frames[index].activation.get() {
            return a;
        }
        let f = self.frames[index];
        let nil = self.nil();
        let class = self.roles.get(Role::ActivationClass);
        let a = self.heap.allocate_live_activation(
            class,
            Space::Actor(self.current as u32),
            f.serial,
            f.method,
            f.receiver,
            f.closure.unwrap_or(nil),
        );
        self.frames[index].activation = Some(a).into();
        a
    }

    /// The index of the live frame an activation handle names.
    fn frame_index(&self, activation: Value) -> Option<usize> {
        let serial = self.heap.activation(activation)?.frame()?;
        self.frames.iter().rposition(|f| f.serial == serial)
    }

    /// The stack range a frame's temps and operands occupy: after its
    /// message receiver, up to the next frame's receiver (or the top).
    fn frame_extent(&self, index: usize) -> core::ops::Range<usize> {
        let start = self.frames[index].bp + 1;
        let end = match self.frames.get(index + 1) {
            Some(above) => above.bp,
            None => self.stack.len(),
        };
        start..end
    }

    /// An activation native (genesis plan, section 2). The current frame is
    /// the one that sent the message; the native's receiver and arguments
    /// are already off the stack.
    fn frame_native(&mut self, native: Native, receiver: Value, args: &[Value]) -> Outcome {
        let nil = self.nil();
        if native == Native::CurrentActivation {
            let top = self.frames.len() - 1;
            return Outcome::Answer(self.ensure_activation(top));
        }
        let Some((method, record_receiver, closure, detached)) =
            self.heap.activation(receiver).map(|a| {
                (
                    a.method(),
                    a.receiver(),
                    a.closure(),
                    a.detached().is_some(),
                )
            })
        else {
            return Outcome::Fail(Reason::WrongKind(0));
        };
        match native {
            Native::ActivationMethod => return Outcome::Answer(method),
            Native::ActivationReceiver => return Outcome::Answer(record_receiver),
            Native::ActivationClosure => return Outcome::Answer(closure),
            _ => {}
        }
        if detached {
            return self.detached_native(native, receiver, args);
        }
        let Some(k) = self.frame_index(receiver) else {
            // A dead activation: no sender, no bci, no temps.
            return match native {
                Native::ActivationSender | Native::ActivationBci => Outcome::Answer(nil),
                Native::ActivationSize => Outcome::Answer(Value::small_integer(0).expect("small")),
                _ => Outcome::Fail(Reason::Dead),
            };
        };
        let extent = self.frame_extent(k);
        let temp = |v: Value| -> Result<usize, Reason> {
            match v.as_small_integer() {
                Some(i) if i >= 1 && (i as u64) <= extent.len() as u64 => {
                    Ok(extent.start + i as usize - 1)
                }
                Some(_) => Err(Reason::OutOfRange(1)),
                None => Err(Reason::WrongKind(1)),
            }
        };
        match native {
            Native::ActivationSender => Outcome::Answer(if k == 0 {
                nil
            } else {
                self.ensure_activation(k - 1)
            }),
            Native::ActivationBci => {
                Outcome::Answer(Value::small_integer(self.frames[k].ip as i64 + 1).expect("small"))
            }
            Native::ActivationSize => {
                Outcome::Answer(Value::small_integer(extent.len() as i64).expect("small"))
            }
            Native::ActivationTempAt => match temp(args[0]) {
                Ok(slot) => Outcome::Answer(self.stack[slot]),
                Err(r) => Outcome::Fail(r),
            },
            Native::ActivationTempAtPut => match temp(args[0]) {
                Ok(slot) => {
                    self.stack[slot] = args[1];
                    Outcome::Answer(args[1])
                }
                Err(r) => Outcome::Fail(r),
            },
            Native::ActivationSetSender => match self.frame_index(args[0]) {
                Some(j) if j < k => {
                    self.cut_back(k, j);
                    Outcome::Answer(receiver)
                }
                _ => Outcome::Fail(Reason::WrongKind(1)),
            },
            _ => Outcome::Fail(Reason::Unsupported),
        }
    }

    /// An activation native on a detached activation (M6 design 4.4): its
    /// fields are the Simulator's to read and write.
    fn detached_native(&mut self, native: Native, receiver: Value, args: &[Value]) -> Outcome {
        let nil = self.nil();
        let is_activation = |vm: &Vm, v: Value| v == nil || vm.heap.activation(v).is_some();
        let arg_ok = match native {
            Native::ActivationSetSender => is_activation(self, args[0]),
            Native::ActivationBciPut => args[0] == nil || args[0].as_small_integer().is_some(),
            Native::ActivationSizePut => args[0]
                .as_small_integer()
                .is_some_and(|n| (0..1 << 16).contains(&n)),
            _ => true,
        };
        if !arg_ok {
            return Outcome::Fail(Reason::WrongKind(1));
        }
        let d = self
            .heap
            .activation(receiver)
            .and_then(|a| a.detached())
            .expect("checked by the caller");
        // A copy: the arms below write the activation (the Simulator's path).
        let (sender, bci, temps) = (d.sender(), d.bci(), d.temps().to_vec());
        let index = |v: Value, len: usize| -> Result<usize, Reason> {
            match v.as_small_integer() {
                Some(i) if i >= 1 && i as usize <= len => Ok(i as usize - 1),
                Some(_) => Err(Reason::OutOfRange(1)),
                None => Err(Reason::WrongKind(1)),
            }
        };
        match native {
            Native::ActivationSender => Outcome::Answer(sender),
            Native::ActivationBci => Outcome::Answer(bci),
            Native::ActivationSize => {
                Outcome::Answer(Value::small_integer(temps.len() as i64).expect("small"))
            }
            Native::ActivationTempAt => match index(args[0], temps.len()) {
                Ok(i) => Outcome::Answer(temps[i]),
                Err(r) => Outcome::Fail(r),
            },
            Native::ActivationTempAtPut => match index(args[0], temps.len()) {
                Ok(i) => {
                    self.heap.set_detached_temp(receiver, i, args[1]);
                    Outcome::Answer(args[1])
                }
                Err(r) => Outcome::Fail(r),
            },
            Native::ActivationSetSender => {
                self.heap.set_detached_sender(receiver, args[0]);
                Outcome::Answer(receiver)
            }
            Native::ActivationBciPut => {
                self.heap.set_detached_bci(receiver, args[0]);
                Outcome::Answer(receiver)
            }
            Native::ActivationSizePut => {
                let n = args[0].as_small_integer().expect("checked") as usize;
                let array_class = self.roles.get(Role::ArrayClass);
                self.heap
                    .resize_detached_temps(receiver, n, nil, array_class);
                Outcome::Answer(receiver)
            }
            Native::ActivationMethodPut => {
                self.heap.set_activation_field(receiver, 0, args[0]);
                Outcome::Answer(receiver)
            }
            Native::ActivationClosurePut => {
                self.heap.set_activation_field(receiver, 2, args[0]);
                Outcome::Answer(receiver)
            }
            Native::ActivationReceiverPut => {
                self.heap.set_activation_field(receiver, 1, args[0]);
                Outcome::Answer(receiver)
            }
            _ => Outcome::Fail(Reason::Unsupported),
        }
    }

    /// Stores `value` in slot `index` (absolute) of `receiver`: a regular
    /// object's slot, an ephemeron's key, value or finalizer, or an unfrozen
    /// method's or mixin's contract field. Answers whether there was one.
    fn store_slot(&mut self, receiver: Value, index: usize, value: Value) -> bool {
        let program = matches!(
            self.heap.format(receiver),
            Some(Format::Method | Format::Mixin)
        );
        let stored = self.store_slot_unflushed(receiver, index, value);
        if stored && program {
            self.flush_lookup_cache();
        }
        stored
    }

    fn store_slot_unflushed(&mut self, receiver: Value, index: usize, value: Value) -> bool {
        if let Some(slots) = self.heap.regular_slots_mut(receiver) {
            return match slots.get_mut(index) {
                Some(slot) => {
                    *slot = value;
                    true
                }
                None => false,
            };
        }
        match self.heap.format(receiver) {
            // The kernel's Ephemeron declares key, value, finalizer.
            Some(Format::Ephemeron) => self.heap.set_ephemeron_field(receiver, index, value),
            // An unfrozen method or mixin built in Newspeak (M6
            // design 4.1): its setters write its contract fields, in
            // `vm slotOf:at:`'s order. A mixin's slot count follows
            // its slot names.
            Some(Format::Method) => self.heap.set_method_field(receiver, index, value),
            Some(Format::Mixin) => {
                let count = self.heap.array_elements(value).map_or(0, <[Value]>::len) as u32;
                self.heap.set_mixin_field(receiver, index, value, count)
            }
            _ => false,
        }
    }

    /// `vm continueAt: a with: v` (M6 design 4.4): the frames above the live
    /// activation `a` leave the stack without unwinding (the library has
    /// unwound), and `a`'s pending send answers `v`. Those frames are not
    /// dead: each becomes a detached activation with its state, the bottom
    /// one's sender `a`, as psoup's heap activations survive a jump, so that
    /// a debugger can still inspect, step or resume the thread they were.
    /// Fails unless `a` is live.
    fn continue_at(&mut self, activation: Value, value: Value) -> Result<(), Reason> {
        let k = self.frame_index(activation).ok_or(Reason::WrongKind(1))?;
        if k + 1 < self.frames.len() {
            self.detach_frames_above(k);
        }
        self.stack.push(value);
        Ok(())
    }

    /// Takes every frame off the stack, each becoming a detached activation
    /// (see [`Vm::detach_frames_above`]); the bottom one has no sender.
    fn detach_all_frames(&mut self) {
        if self.frames.is_empty() {
            return;
        }
        let nil = self.nil();
        self.detach_frames_from(0, nil);
    }

    /// Takes the frames above frame `k` off the stack, each becoming a
    /// detached activation (its handle made if it had none) with its temps
    /// and operands, its bci and its sender's handle.
    fn detach_frames_above(&mut self, k: usize) {
        let below = self.ensure_activation(k);
        self.detach_frames_from(k + 1, below);
    }

    /// Detaches frames `from` and up, the lowest one's sender `below`.
    fn detach_frames_from(&mut self, from: usize, below: Value) {
        for i in from..self.frames.len() {
            self.ensure_activation(i);
        }
        let popped = self.frames.split_off(from);
        let tops: Vec<usize> = popped
            .iter()
            .skip(1)
            .map(|f| f.bp)
            .chain(core::iter::once(self.stack.len()))
            .collect();
        let mut sender = below;
        for (f, top) in popped.iter().zip(tops) {
            let temps = self.stack[f.bp + 1..top].to_vec();
            let handle = f.activation.expect("made above");
            let bci = Value::small_integer(f.ip as i64 + 1).expect("small");
            let array_class = self.roles.get(Role::ArrayClass);
            self.heap
                .detach_activation(handle, sender, bci, temps, array_class);
            sender = handle;
        }
        self.stack.truncate(popped[0].bp);
    }

    /// `vm resumeActivation: top` (M6 design 4.4): the chain of detached
    /// activations from `top` down to the current frame becomes frames, the
    /// bottom one called from the current frame's pending send, and the run
    /// continues at `top`. Each handle keeps its identity and becomes live.
    /// Checked before anything changes; fails if the chain does not end at
    /// the current frame or an activation in it is not runnable.
    fn resume_activation(&mut self, top: Value) -> Result<(), Reason> {
        let current = self
            .frames
            .last()
            .and_then(|f| f.activation.get())
            .ok_or(Reason::WrongKind(1))?;
        let mut chain = Vec::new();
        let mut a = top;
        loop {
            let record = self.heap.activation(a).ok_or(Reason::WrongKind(1))?;
            let Some(d) = &record.detached() else {
                break;
            };
            if chain.len() > MAX_FRAMES {
                return Err(Reason::WrongKind(1));
            }
            let method = self
                .heap
                .method(record.method())
                .ok_or(Reason::WrongKind(1))?;
            let bci = d.bci().as_small_integer().ok_or(Reason::WrongKind(1))?;
            if bci < 1 || bci as usize > method.bytecode().len() {
                return Err(Reason::WrongKind(1));
            }
            let arity = match self.heap.closure(record.closure()) {
                Some(c) => c.num_args() as usize,
                None => method.header().arg_count as usize,
            };
            if d.temps().len() < arity {
                return Err(Reason::WrongKind(1));
            }
            chain.push(a);
            a = d.sender();
        }
        if a != current || chain.is_empty() {
            return Err(Reason::WrongKind(1));
        }
        if self.frames.len() + chain.len() > MAX_FRAMES {
            return Err(Reason::Exhausted(natives::Resource::Stack));
        }
        for &handle in chain.iter().rev() {
            let serial = self.take_serial();
            let (_, bci, temps) = self
                .heap
                .attach_activation(handle, serial)
                .expect("checked above");
            let record = self.heap.activation(handle).expect("checked above");
            let (method, receiver, closure) =
                (record.method(), record.receiver(), record.closure());
            let nil = self.nil();
            let closure = (closure != nil).then_some(closure);
            let arity = match closure.and_then(|c| self.heap.closure(c)) {
                Some(c) => c.num_args() as usize,
                None => {
                    self.heap
                        .method(method)
                        .expect("checked")
                        .header()
                        .arg_count as usize
                }
            };
            let bp = self.stack.len();
            self.stack.push(closure.unwrap_or(receiver));
            self.stack.extend(temps.iter().copied());
            let (literals, mixin) = {
                let m = self.heap.method(method).expect("checked");
                (m.literals(), m.mixin())
            };
            self.frames.push(Frame {
                serial,
                method,
                code: 0,
                literals,
                mixin,
                receiver,
                bp,
                arg_count: arity,
                lp: bp + 1 + arity,
                ip: bci.as_small_integer().expect("checked") as usize - 1,
                activation: Some(handle).into(),
                closure: closure.into(),
            });
        }
        Ok(())
    }

    /// `vm runNative:receiver:arguments:` (M6 design 4.4): runs a native or
    /// accessor method for the Simulator, which has no frame for it, and
    /// answers what it did: {0. result}, {1. the failure to signal}, {2.
    /// receiver. selector. arguments} or {3. closure. arguments}.
    fn run_native_for_simulator(
        &mut self,
        method: Value,
        receiver: Value,
        arguments: Value,
        host: &mut dyn Host,
    ) -> Result<Value, Reason> {
        let header = self
            .heap
            .method(method)
            .ok_or(Reason::WrongKind(1))?
            .header();
        let args = self
            .heap
            .array_elements(arguments)
            .ok_or(Reason::WrongKind(3))?
            .to_vec();
        if args.len() != header.arg_count as usize {
            return Err(Reason::WrongKind(3));
        }
        let small = |n: i64| Value::small_integer(n).expect("small");
        let parts: Vec<Value> = match header.kind {
            MethodKind::Ordinary => return Err(Reason::WrongKind(1)),
            MethodKind::ReturnSelf => alloc::vec![small(0), receiver],
            MethodKind::Getter => {
                let index = self
                    .slot_index(method, receiver, header.slot)
                    .map_err(|_| Reason::WrongKind(2))?;
                let value = match self.heap.regular_slots(receiver) {
                    Some(slots) => slots.get(index).copied(),
                    None => natives::readable_fields(&self.heap, receiver)
                        .and_then(|f| f.get(index).copied()),
                }
                .ok_or(Reason::WrongKind(2))?;
                alloc::vec![small(0), value]
            }
            MethodKind::Setter => {
                let index = self
                    .slot_index(method, receiver, header.slot)
                    .map_err(|_| Reason::WrongKind(2))?;
                let flags = self.heap.flags(receiver);
                if flags & FROZEN != 0 || (flags & VALUE != 0 && !self.is_value(args[0])) {
                    let failure = self.new_failure(
                        Native::SlotStore,
                        receiver,
                        args,
                        Reason::WrongKind(0),
                        host,
                    );
                    alloc::vec![small(1), failure]
                } else {
                    if !self.store_slot(receiver, index, args[0]) {
                        return Err(Reason::WrongKind(2));
                    }
                    alloc::vec![small(0), receiver]
                }
            }
            MethodKind::Native => {
                let native = Native::from_id(header.native).ok_or(Reason::WrongKind(1))?;
                if native == Native::MethodBytecodePut {
                    self.pin_code_of(receiver);
                }
                let outcome = {
                    let mut ctx = NativeContext {
                        heap: &mut self.heap,
                        roles: &self.roles,
                        host,
                        clock: &mut self.clock,
                        space: Space::Actor(self.current as u32),
                    };
                    natives::invoke(native, receiver, &args, &mut ctx)
                };
                if native == Native::MethodHeaderPut {
                    self.flush_lookup_cache();
                }
                let outcome = match outcome {
                    Outcome::Frame(op) => self.frame_native(op, receiver, &args),
                    other => other,
                };
                match outcome {
                    Outcome::Answer(v) => alloc::vec![small(0), v],
                    Outcome::Fail(reason) => {
                        let failure = self.new_failure(native, receiver, args, reason, host);
                        alloc::vec![small(1), failure]
                    }
                    Outcome::TailSend {
                        receiver: r,
                        selector,
                        args: a,
                    } => {
                        let selector = self.symbol(selector);
                        let array_class = self.roles.get(Role::ArrayClass);
                        let a = self.heap.allocate(
                            array_class,
                            Space::Actor(self.current as u32),
                            Body::Array(a),
                        );
                        alloc::vec![small(2), r, selector, a]
                    }
                    Outcome::ActivateClosure { closure, args: a } => {
                        let array_class = self.roles.get(Role::ArrayClass);
                        let a = self.heap.allocate(
                            array_class,
                            Space::Actor(self.current as u32),
                            Body::Array(a),
                        );
                        alloc::vec![small(3), closure, a]
                    }
                    Outcome::ActivateReceiver => {
                        let array_class = self.roles.get(Role::ArrayClass);
                        let a = self.heap.allocate(
                            array_class,
                            Space::Actor(self.current as u32),
                            Body::Array(args.clone()),
                        );
                        alloc::vec![small(3), receiver, a]
                    }
                    // A native that changes the VM's own state (turns,
                    // actors, the heap, the program) is not simulated.
                    _ => {
                        let failure =
                            self.new_failure(native, receiver, args, Reason::Unsupported, host);
                        alloc::vec![small(1), failure]
                    }
                }
            }
        };
        let array_class = self.roles.get(Role::ArrayClass);
        Ok(self.heap.allocate(
            array_class,
            Space::Actor(self.current as u32),
            Body::Array(parts),
        ))
    }

    /// Makes frame `j` the sender of frame `k` (j < k): the frames in between
    /// are retired and their stack contents removed, so a return from `k`
    /// lands in `j`, which receives the answer where its pending send's
    /// receiver was.
    fn cut_back(&mut self, k: usize, j: usize) {
        if j + 1 == k {
            return;
        }
        let from = self.frames[j + 1].bp;
        let to = self.frames[k].bp;
        let removed: Vec<Frame> = self.frames.drain(j + 1..k).collect();
        for f in &removed {
            self.retire(f);
        }
        self.stack.drain(from..to);
        let delta = to - from;
        for f in &mut self.frames[j + 1..] {
            f.bp -= delta;
            f.lp -= delta;
        }
    }

    /// The bytecode `f` runs: its method's, or the code pinned for it.
    #[inline]
    fn frame_code(&self, f: &Frame) -> &Rc<[u8]> {
        if f.code == 0 {
            self.heap
                .method(f.method)
                .map_or(&self.no_code, |m| m.bytecode())
        } else {
            &self.pinned_codes[f.code as usize - 1]
        }
    }

    /// The top frame's bytecode.
    #[inline]
    fn top_code(&self) -> &Rc<[u8]> {
        self.frame_code(self.frames.last().expect("a frame"))
    }

    /// Before `Method>>bytecode:` replaces `method`'s bytecode: every frame
    /// that runs it keeps the code it began with.
    fn pin_code_of(&mut self, method: Value) {
        let Some(code) = self.heap.method(method).map(|m| m.bytecode().clone()) else {
            return;
        };
        if !self
            .frames
            .iter()
            .any(|f| f.code == 0 && f.method == method)
        {
            return;
        }
        self.pinned_codes.push(code);
        let k = self.pinned_codes.len() as u32;
        for f in &mut self.frames {
            if f.code == 0 && f.method == method {
                f.code = k;
            }
        }
    }

    /// Marks the handle of a frame that has returned or been unwound as dead.
    fn retire(&mut self, frame: &Frame) {
        if let Some(a) = frame.activation.get() {
            self.heap.set_activation_frame(a, None);
        }
    }

    /// Starts the next turn: round robin, the first actor after the current
    /// one with a packet in its mailbox, which it delivers with
    /// `messageLoop dispatchPacket: packet`; failing that, the actor with the
    /// earliest timer, after waiting for it, with `messageLoop
    /// dispatchMessage: nil port: nil`. With neither, the run is over.
    fn next_turn(&mut self, host: &mut dyn Host) -> Result<Option<Completion>, VmError> {
        if let Some(code) = self.exited {
            return Ok(Some(Completion::Exited(code)));
        }
        let n = self.actors.len();
        for k in 1..=n {
            let a = (self.current + k) % n;
            if let Some(packet) = self.actors[a].mailbox.pop_front() {
                self.current = a;
                let selector = self.symbol("dispatchPacket:");
                return self.dispatch_to_loop(selector, &[packet], host);
            }
        }
        // An actor a callback ran in while idle: its loop drains the sends
        // the callback queued.
        if let Some(a) = (0..n).find(|&a| self.actors[a].poked) {
            self.actors[a].poked = false;
            self.current = a;
            let nil = self.nil();
            return self.dispatch(nil, host);
        }
        let earliest = (0..n)
            .filter(|&a| self.actors[a].wakeup > 0)
            .min_by_key(|&a| (self.actors[a].wakeup, a));
        match earliest {
            Some(a) if !host.blocks() && self.clock.now(host) < self.actors[a].wakeup => Ok(Some(
                Completion::Waiting(self.clock.host(self.actors[a].wakeup)),
            )),
            Some(a) => {
                host.wait_until(self.clock.host(self.actors[a].wakeup));
                self.actors[a].wakeup = 0;
                self.current = a;
                let nil = self.nil();
                self.dispatch(nil, host)
            }
            None => Ok(Some(Completion::Returned(self.nil()))),
        }
    }

    /// Starts a turn: `messageLoop dispatchMessage: message port: nil`.
    fn dispatch(
        &mut self,
        message: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let selector = self.roles.get(Role::DispatchMessageSelector);
        let nil = self.nil();
        self.dispatch_to_loop(selector, &[message, nil], host)
    }

    /// Sends the running actor's message loop `selector` with `args`,
    /// whatever the method's access (the loop's entry points are private).
    fn dispatch_to_loop(
        &mut self,
        selector: Value,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver = self.actors[self.current].message_loop;
        let sel = self.selector_bytes(selector)?;
        let mut class = Some(self.class_of(receiver));
        while let Some(c) = class {
            if let Some(m) = self.method_at(c, &sel)? {
                self.stack.push(receiver);
                self.stack.extend(args.iter().copied());
                return self.activate(m, args.len(), host);
            }
            class = self.superclass(c)?;
        }
        Err(VmError::MissingUpcall("the message loop's entry point"))
    }

    /// The remote-representation rules (`actor-semantics.tex`, RR-Same to
    /// RR-Promise) for `v` going from actor `from` to actor `to`: a far
    /// reference into `to` becomes its target; any other far reference, any
    /// promise record and any value passes as itself; any other object
    /// becomes a new far reference into `from`, held by `to`.
    fn remote_representation(&mut self, v: Value, from: usize, to: usize) -> Value {
        match self.heap.format(v) {
            None => v,
            Some(Format::FarRef) => {
                let (actor, target) = self.heap.far_ref(v).expect("a far reference");
                if actor as usize == to { target } else { v }
            }
            Some(Format::Promise) => v,
            _ if from == to => v,
            Some(_) if self.is_value(v) => v,
            Some(_) => {
                let class = self.roles.get(Role::FarReferenceClass);
                let r = self.heap.allocate(
                    class,
                    Space::Actor(to as u32),
                    Body::FarRef {
                        actor: from as u32,
                        target: v,
                    },
                );
                self.heap.add_flags(r, VALUE);
                r
            }
        }
    }

    /// Settles promise record `record` (Π) from the running actor: with
    /// `value` (in its terms) as the resolution or the problem, or, for a
    /// resolution that is itself a promise record, by forwarding to it.
    /// Every waiter gets a packet. Answers false, changing nothing, if the
    /// record was not pending.
    fn settle(&mut self, record: Value, state: u8, value: Value) -> bool {
        let pending = self
            .heap
            .promise(record)
            .is_some_and(|p| p.state() == PromiseRecord::PENDING);
        if !pending {
            return false;
        }
        let mut value = self.neutral(value);
        let mut state = state;
        if state == PromiseRecord::FULFILLED && natives::is_promise(&self.heap, value) {
            if natives::last_promise(&self.heap, value) == record {
                state = PromiseRecord::BROKEN;
                value = self.new_string("Cyclic resolution");
            } else {
                state = PromiseRecord::FORWARDED;
            }
        }
        self.heap.set_promise(record, state, value);
        let nil = self.nil();
        let (waiters, queue) = self
            .heap
            .take_promise_lists(record, nil)
            .expect("checked above");
        if state == PromiseRecord::FORWARDED {
            // The queue moves to the end of the chain (or is delivered, if
            // that has settled).
            let last = natives::last_promise(&self.heap, value);
            let Some(q) = self.heap.promise(last) else {
                unreachable!("a chain of promise records ends in one")
            };
            let (s, v) = (q.state(), q.value());
            if s == PromiseRecord::PENDING {
                let array_class = self.roles.get(Role::ArrayClass);
                self.heap.push_promise_queue(last, &queue, array_class);
            } else {
                for entry in queue {
                    self.deliver(entry, s, v);
                }
            }
        } else {
            for entry in queue {
                self.deliver(entry, state, value);
            }
        }
        for w in waiters {
            self.notify(w, state, value);
        }
        true
    }

    /// `v` in no actor's terms: a non-value near object of the running actor
    /// becomes a far reference into it (RR-Near-Far); anything else is itself.
    fn neutral(&mut self, v: Value) -> Value {
        match self.heap.format(v) {
            Some(Format::FarRef | Format::Promise) | None => v,
            Some(_) if self.is_value(v) => v,
            Some(_) => {
                let current = self.current as u32;
                let class = self.roles.get(Role::FarReferenceClass);
                let r = self.heap.allocate(
                    class,
                    Space::Actor(current),
                    Body::FarRef {
                        actor: current,
                        target: v,
                    },
                );
                self.heap.add_flags(r, VALUE);
                r
            }
        }
    }

    /// Delivers a queued eventual send (`{sending actor. selector. result
    /// record. arguments...}`) to a promise record that has settled with
    /// `state` and `value` (Route-Fulfilled, Route-Broken): to a resolution
    /// that is a far reference, as a packet to its actor; to a value, as a
    /// packet to the sender's actor; to a broken promise, by breaking the
    /// result record with the same problem.
    fn deliver(&mut self, entry: Value, state: u8, value: Value) {
        let elements = self.heap.array_elements(entry).expect("an Array").to_vec();
        let sender = elements[0].as_small_integer().expect("an actor number") as u32;
        let result = elements[2];
        if state == PromiseRecord::BROKEN {
            if natives::is_promise(&self.heap, result) {
                self.settle(result, PromiseRecord::BROKEN, value);
            }
            return;
        }
        let to = match self.heap.far_ref(value) {
            Some((actor, _)) => actor,
            None => sender,
        };
        let mut packet = Vec::with_capacity(elements.len());
        packet.push(value);
        packet.extend_from_slice(&elements[1..]);
        let packet: Vec<Value> = packet
            .into_iter()
            .map(|v| natives::localize(&self.heap, v, to))
            .collect();
        let array_class = self.roles.get(Role::ArrayClass);
        let copy = self
            .heap
            .allocate(array_class, Space::Actor(to), Body::Array(packet));
        self.actors[to as usize].mailbox.push_back(copy);
    }

    /// Posts to the library promise that far reference `waiter` reaches
    /// `resolveRemotely: value` (fulfilled, or forwarded to the record
    /// `value`) or `breakRemotely: value`.
    fn notify(&mut self, waiter: Value, state: u8, value: Value) {
        let Some((to, _)) = self.heap.far_ref(waiter) else {
            unreachable!("waiters are far references")
        };
        let selector = if state == PromiseRecord::BROKEN {
            self.symbol("breakRemotely:")
        } else {
            self.symbol("resolveRemotely:")
        };
        let nil = self.nil();
        let packet: Vec<Value> = [waiter, selector, nil, value]
            .into_iter()
            .map(|v| natives::localize(&self.heap, v, to))
            .collect();
        let array_class = self.roles.get(Role::ArrayClass);
        let copy = self
            .heap
            .allocate(array_class, Space::Actor(to), Body::Array(packet));
        self.actors[to as usize].mailbox.push_back(copy);
    }

    /// Forwards each object `map` names (by reference) to its value, in the
    /// heap and in every root the VM holds (`commit:`'s forwarding pass;
    /// also `reclassify:as:` when the object moved).
    fn forward_everywhere(&mut self, map: &BTreeMap<u64, Value>) {
        let forward = |v: Value| match v.as_reference() {
            Some(i) => map.get(&i).copied().unwrap_or(v),
            None => v,
        };
        self.heap.forward_identities(&forward);
        // References were rewritten across the heap, old objects
        // included, without the barrier.
        self.heap.require_full_collection();
        for v in &mut self.stack {
            *v = forward(*v);
        }
        for f in &mut self.frames {
            f.receiver = forward(f.receiver);
            f.closure = f.closure.map(forward);
            f.literals = forward(f.literals);
            f.mixin = forward(f.mixin);
        }
        let pairs: Vec<(Role, Value)> = self.roles.pairs().collect();
        for (role, v) in pairs {
            self.roles.set(role, forward(v));
        }
        for a in &mut self.actors {
            a.message_loop = forward(a.message_loop);
            for p in a.mailbox.iter_mut() {
                *p = forward(*p);
            }
        }
        for e in &mut self.expats {
            e.0 = forward(e.0);
        }
        self.rebuild_expat_index();
        for v in self.symbols.values_mut() {
            *v = forward(*v);
        }
        for v in &mut self.in_flight {
            *v = forward(*v);
        }
    }

    /// `vm commit:` (operation list, section 6; M6 design 4.3): validates
    /// the change set, then, all or nothing, reshapes the instances its
    /// layout maps name, forwards each old object's identity to its new one,
    /// freezes the new program objects and what they reach of the program,
    /// and bumps the program version. Running frames keep their methods.
    /// Fails with the index of the malformed part (1 the pairs, 2 a layout
    /// map) before changing anything.
    fn commit(&mut self, change_set: Value) -> Result<(), u32> {
        let parts = self
            .heap
            .array_elements(change_set)
            .filter(|p| p.len() == 3)
            .map(<[Value]>::to_vec)
            .ok_or(1u32)?;
        let olds = self.heap.array_elements(parts[0]).ok_or(1u32)?.to_vec();
        let news = self.heap.array_elements(parts[1]).ok_or(1u32)?.to_vec();
        if olds.len() != news.len() || olds.iter().any(|o| o.as_reference().is_none()) {
            return Err(1);
        }
        let maps = self.heap.array_elements(parts[2]).ok_or(2u32)?.to_vec();
        let mut layouts = Vec::with_capacity(maps.len());
        for m in maps {
            let entry = self
                .heap
                .array_elements(m)
                .filter(|e| e.len() == 3)
                .map(<[Value]>::to_vec)
                .ok_or(2u32)?;
            let remap: Vec<usize> = self
                .heap
                .array_elements(entry[2])
                .ok_or(2u32)?
                .iter()
                .map(|v| v.as_small_integer().filter(|&i| i >= 0).map(|i| i as usize))
                .collect::<Option<Vec<usize>>>()
                .ok_or(2u32)?;
            layouts.push((entry[0], entry[1], remap));
        }
        // Reshape instances: identity, flags and actor are kept. An instance
        // whose size changes moves (the arena does not grow objects in
        // place); references to it are forwarded below with the rest.
        let nil = self.nil();
        let mut moved: Vec<(u64, Value)> = Vec::new();
        for (old_class, new_class, remap) in &layouts {
            let instances: Vec<Value> = self
                .heap
                .objects()
                .filter(|&v| {
                    self.heap.class(v) == Some(*old_class)
                        && self.heap.format(v) == Some(Format::Regular)
                })
                .collect();
            for v in instances {
                let old = self.heap.regular_slots(v).expect("filtered");
                let slots: Vec<Value> = remap
                    .iter()
                    .map(|&i| {
                        if i == 0 {
                            nil
                        } else {
                            old.get(i - 1).copied().unwrap_or(nil)
                        }
                    })
                    .collect();
                let now = self.heap.reshape(v, *new_class, slots);
                if now != v {
                    moved.push((v.as_reference().expect("an object"), now));
                }
            }
        }
        // Each new object takes its old one's identity hash, as psoup's
        // become copies it: identity-keyed tables (a Map keyed by a mixin)
        // hold the old object at its hash, and after forwarding they hold
        // the new one, which must hash the same. It takes the old sequence
        // number; the old object, unreachable once forwarded, keeps the new
        // one. A new object named twice takes the first old one's.
        let mut renumbered: BTreeSet<u64> = BTreeSet::new();
        for (o, n) in olds.iter().zip(news.iter()) {
            let Some(r) = n.as_reference() else { continue };
            if o != n && renumbered.insert(r) {
                self.heap.exchange_hashes(*o, *n);
            }
        }
        // Forward identities, in the heap and in every root the VM holds.
        let mut map: BTreeMap<u64, Value> = olds
            .iter()
            .zip(news.iter())
            .filter(|(o, n)| o != n)
            .map(|(o, n)| (o.as_reference().expect("checked"), *n))
            .collect();
        map.extend(moved);
        if !map.is_empty() {
            self.forward_everywhere(&map);
        }
        // Freeze the new program: each new method, mixin and class, and the
        // methods and method arrays its mixins hold.
        let mut pending: Vec<Value> = news;
        let mut seen = alloc::collections::BTreeSet::new();
        while let Some(v) = pending.pop() {
            if !seen.insert(v.as_reference()) {
                continue;
            }
            let Some(format) = self.heap.format(v) else {
                continue;
            };
            if self.heap.flags(v) & FROZEN != 0 {
                continue;
            }
            match format {
                Format::Method => {
                    let literals = self.heap.method(v).expect("a method").literals();
                    self.heap.add_flags(v, FROZEN);
                    pending.push(literals);
                }
                Format::Mixin => {
                    let m = self.heap.mixin(v).expect("a mixin");
                    let (methods, class_mixin) = (m.methods(), m.class_mixin());
                    self.heap.add_flags(v, FROZEN);
                    pending.push(methods);
                    pending.push(class_mixin);
                }
                Format::Class | Format::Metaclass => {
                    let mixin = self.heap.behavior(v).expect("a class").mixin();
                    self.heap.add_flags(v, FROZEN);
                    pending.push(mixin);
                }
                // A mixin's methods, a method's literals: followed, not
                // frozen, so that only program objects are.
                Format::Array => {
                    let e = self.heap.fields(v).expect("an array").to_vec();
                    pending.extend(e);
                }
                _ => {}
            }
        }
        self.program_version += 1;
        self.flush_lookup_cache();
        Ok(())
    }

    /// `vm reclassify: object as: class`, a one-command commit of the
    /// formal semantics' `changeObjectClass` (`reflection-semantics.tex`,
    /// eq. `class-object-heap-effects`; operation list, sections 4 and 6):
    /// sets `object`'s class to `class`, then reconciles its layout
    /// (eq. `reconcile-object-layout`): a slot is identified by its mixin
    /// application and its index there, so the slots of every application
    /// both chains share keep their values, and the new class's other slots
    /// start as nil. The nested-class caches are slots of their application,
    /// so they are kept or dropped with it (`reconcileNestedCaches`). Answers
    /// where `object` is now: a reshape that changes its size moves it, and
    /// every reference to it is forwarded. Fails, before changing anything,
    /// with 1 if `object` is not an ordinary object (a Regular one that is
    /// not frozen, a value or shared, nor of a class the VM gives a meaning
    /// to), or 2 if `class` is not a class whose instances are ordinary
    /// objects, or if a running activation on `object` would no longer have
    /// its current class on `object`'s class chain
    /// (eq. `live-activation-record-validity`).
    fn reclassify(&mut self, object: Value, class: Value) -> Result<Value, u32> {
        let kernel = [
            Role::AlienClass,
            Role::FarReferenceClass,
            Role::ExpatClass,
            Role::MediumIntegerClass,
        ];
        let kernel_class = |vm: &Self, c: Value| kernel.iter().any(|&r| vm.roles.get(r) == c);
        let old_class = self.class_of(object);
        if self.heap.format(object) != Some(Format::Regular)
            || self.heap.flags(object) & (FROZEN | VALUE | SHARED) != 0
            || kernel_class(self, old_class)
        {
            return Err(1);
        }
        if self.heap.format(class) != Some(Format::Class)
            || self.heap.flags(class) & VALUE_CLASS != 0
            || kernel_class(self, class)
            || natives::basic_new_regular(&self.heap, &self.roles, class).is_none()
        {
            return Err(2);
        }
        // Each application in a chain, from the top, with its first slot's
        // index and its slot count.
        let chain = |vm: &Self, c: Value| -> Result<Vec<(Value, usize, usize)>, VmError> {
            let mut applications = Vec::new();
            let mut k = Some(c);
            while let Some(a) = k {
                if applications.len() > MAX_FRAMES {
                    return Err(VmError::Malformed("cyclic superclass chain"));
                }
                let b = vm
                    .heap
                    .behavior(a)
                    .ok_or(VmError::Malformed("class expected"))?;
                let n = vm
                    .heap
                    .mixin(b.mixin())
                    .ok_or(VmError::Malformed("mixin expected"))?
                    .slot_count() as usize;
                applications.push((a, 0, n));
                k = vm.superclass(a)?;
            }
            applications.reverse();
            let mut first = 0;
            for e in &mut applications {
                e.1 = first;
                first += e.2;
            }
            Ok(applications)
        };
        let old = chain(self, old_class).map_err(|_| 1u32)?;
        let new = chain(self, class).map_err(|_| 2u32)?;
        // A running activation on the object keeps its current class (the
        // application of its method's mixin), which must stay on the chain.
        for f in &self.frames {
            if f.receiver != object {
                continue;
            }
            if let Ok(current) = self.find_application_of(f.mixin, old_class)
                && !new.iter().any(|&(a, _, _)| a == current)
            {
                return Err(2);
            }
        }
        let nil = self.nil();
        let slots: Vec<Value> = {
            let before = self.heap.regular_slots(object).expect("checked");
            new.iter()
                .flat_map(|&(a, _, n)| {
                    let kept = old
                        .iter()
                        .find(|&&(b, _, _)| b == a)
                        .map(|&(_, first, _)| first);
                    (0..n).map(move |j| match kept {
                        Some(first) => before.get(first + j).copied().unwrap_or(nil),
                        None => nil,
                    })
                })
                .collect()
        };
        let now = self.heap.reshape(object, class, slots);
        if now != object {
            let map = BTreeMap::from([(object.as_reference().expect("an object"), now)]);
            self.forward_everywhere(&map);
        }
        self.program_version += 1;
        self.flush_lookup_cache();
        Ok(now)
    }

    /// Rule Native-Fail: allocates the failure exception and sends it
    /// #signal; its answer is the send's answer.
    fn native_failure(
        &mut self,
        native: Native,
        receiver: Value,
        args: Vec<Value>,
        reason: Reason,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let failure = self.new_failure(native, receiver, args, reason, host);
        self.stack.push(failure);
        let signal = self.symbol("signal");
        self.ordinary_send(signal, 0, host)
    }

    /// `v` as it crosses to the host (operation list, section 10): nil,
    /// Booleans, Integers within 2^53, Floats and Strings by value,
    /// ByteArrays as copies of their bytes, Aliens as their references,
    /// closures as new expats owned by the running actor; anything else
    /// fails with `#wrongKind: index`.
    fn marshal_out(&mut self, v: Value, index: u32) -> Result<HostValue, Reason> {
        if v == self.nil() {
            return Ok(HostValue::Null);
        }
        if v == self.roles.get(Role::True) {
            return Ok(HostValue::Bool(true));
        }
        if v == self.roles.get(Role::False) {
            return Ok(HostValue::Bool(false));
        }
        if let Some(n) = v.as_small_integer() {
            // Beyond 2^53 exactly, as an Integer (Eastasia's FFI design,
            // section 4): a host that takes none refuses it.
            if n.abs() > natives::HOST_EXACT {
                return Ok(HostValue::Integer(n));
            }
            return Ok(HostValue::Number(n as f64));
        }
        if let Some(r) = natives::alien_reference_in(&self.heap, &self.roles, v) {
            return Ok(if r == 0 {
                HostValue::Undefined
            } else {
                HostValue::Ref(r)
            });
        }
        match self.heap.format(v) {
            Some(Format::Float) => Ok(HostValue::Number(self.heap.float(v).expect("a float"))),
            Some(Format::Bytes) => Ok(HostValue::Bytes(
                self.heap.bytes(v).expect("bytes").to_vec(),
            )),
            Some(Format::String) => {
                match core::str::from_utf8(self.heap.bytes(v).expect("bytes")) {
                    Ok(s) => Ok(HostValue::String(String::from(s))),
                    Err(_) => Err(Reason::WrongKind(index)),
                }
            }
            Some(Format::Closure) => {
                let owner = self.current as u32;
                if let Some(&id) = self.expat_index.get(&(v.to_bits(), owner)) {
                    return Ok(HostValue::Expat(id));
                }
                let id = match self.free_expats.pop_first() {
                    Some(id) => {
                        self.expats[id as usize] = (v, owner);
                        id
                    }
                    None => {
                        self.expats.push((v, owner));
                        self.expats.len() as u32 - 1
                    }
                };
                self.expat_index.insert((v.to_bits(), owner), id);
                Ok(HostValue::Expat(id))
            }
            Some(Format::LargeInteger) => {
                let (negative, magnitude) = self.heap.large_integer(v).expect("a large integer");
                crate::bigint::BigInt::from_bytes(negative, magnitude)
                    .to_i64()
                    .map(HostValue::Integer)
                    .ok_or(Reason::OutOfRange(index))
            }
            _ => Err(Reason::WrongKind(index)),
        }
    }

    /// A host value as it arrives in Newspeak, allocated in `space`: `null`
    /// as nil, `undefined` and host objects as Aliens, integral numbers
    /// within 2^53 as Integers, bytes as a new ByteArray.
    fn marshal_in(&mut self, v: HostValue, space: Space) -> Value {
        let alien = |vm: &mut Vm, r: u32| {
            let class = vm.roles.get(Role::AlienClass);
            let reference = Value::small_integer(i64::from(r)).expect("small");
            vm.heap
                .allocate(class, space, Body::Regular(alloc::vec![reference]))
        };
        match v {
            HostValue::Undefined => alien(self, 0),
            HostValue::Null => self.nil(),
            HostValue::Bool(b) => self.roles.get(if b { Role::True } else { Role::False }),
            HostValue::Number(x) => {
                if libm::trunc(x) == x && x.abs() <= natives::HOST_EXACT as f64 {
                    Value::small_integer(x as i64).expect("small")
                } else {
                    let x = if x.is_nan() { f64::NAN } else { x };
                    let class = self.roles.get(Role::FloatClass);
                    self.heap.allocate(class, space, Body::Float(x))
                }
            }
            HostValue::Integer(n) => match Value::small_integer(n) {
                Some(v) => v,
                None => {
                    let (negative, magnitude) = crate::bigint::BigInt::from_i64(n).to_bytes();
                    let class = self.roles.get(Role::LargeIntegerClass);
                    self.heap.allocate(
                        class,
                        space,
                        Body::LargeInteger {
                            negative,
                            magnitude,
                        },
                    )
                }
            },
            HostValue::String(s) => {
                let class = self.roles.get(Role::StringClass);
                self.heap
                    .allocate(class, space, Body::String(s.as_bytes().to_vec()))
            }
            HostValue::Ref(r) => {
                if r > crate::host::HOST_GLOBAL {
                    self.host_references.insert(r);
                }
                alien(self, r)
            }
            HostValue::Expat(r) => alien(self, r),
            HostValue::Bytes(b) => {
                let class = self.roles.get(Role::ByteArrayClass);
                self.heap.allocate(class, space, Body::Bytes(b))
            }
        }
    }

    /// Runs `closure` with the Array `arguments` as a callback: above the
    /// boundary frame (the callback-dispatch method, role 28), whose
    /// `on: Exception do:` stops exceptions and through which a non-local
    /// return raises `cannotReturn:`; nothing else runs meanwhile. Answers
    /// the boundary's `{true. result}` or `{false. description}`.
    fn run_callback(
        &mut self,
        closure: Value,
        arguments: Value,
        host: &mut dyn Host,
    ) -> Result<(bool, Value), VmError> {
        let method = self.roles.get(Role::CallbackDispatchMethod);
        if method == self.nil() {
            return Err(VmError::MissingUpcall("the callback-dispatch method"));
        }
        let base = self.frames.len();
        self.stack.push(closure);
        self.stack.push(arguments);
        if let Some(done) = self.activate(method, 1, host)? {
            return Err(self.callback_ended(done));
        }
        // A callback with no turn under it (an event from the page while
        // the VM is idle) runs as a turn does: the fast loop, compiled code
        // where the host runs it. One inside a turn steps, so as never to
        // run past its own frames.
        let idle = base == 0 && self.step_limit.is_none();
        let was_idle = core::mem::replace(&mut self.callback_idle, idle);
        let ran = self.run_callback_frames(base, idle, host);
        self.callback_idle = was_idle;
        ran?;
        let answer = self
            .stack
            .pop()
            .ok_or_else(|| VmError::Malformed("empty stack"))?;
        let pair = self
            .heap
            .array_elements(answer)
            .filter(|e| e.len() == 2)
            .map(<[Value]>::to_vec)
            .ok_or_else(|| VmError::Malformed("the callback boundary answered no pair"))?;
        Ok((pair[0] == self.roles.get(Role::True), pair[1]))
    }

    /// Runs the frames above `base` (a callback's) to their end: by `step`,
    /// or (`idle`: no frame under them) as the event loop runs a turn.
    fn run_callback_frames(
        &mut self,
        base: usize,
        idle: bool,
        host: &mut dyn Host,
    ) -> Result<(), VmError> {
        while self.frames.len() > base {
            if !idle {
                if self.heap.under_pressure() {
                    self.relieve_pressure()?;
                }
                if self.gc_due() {
                    self.scheduled_collection(host);
                }
                if let Step::Done(done) = self.step(host)? {
                    return Err(self.callback_ended(done));
                }
                continue;
            }
            // The event loop's checks (no checkpoint inside a callback; a
            // replay's stop may fall in an idle one).
            if self.heap.allocation_counter() >= self.safepoint_at || self.heap.pressure {
                if self.heap.under_pressure() {
                    self.relieve_pressure()?;
                }
                if self.gc_due() {
                    self.scheduled_collection(host);
                }
                if self.stop_due() {
                    return Err(self.stop_now());
                }
                self.safepoint_at = self.next_safepoint();
            }
            self.interrupt_countdown -= 1;
            if self.interrupt_countdown == 0 {
                self.interrupt_countdown = INTERRUPT_INTERVAL;
                if host.interrupted() {
                    return Err(VmError::Interrupted);
                }
            }
            if self.may_enter_compiled()
                && let Some((code, block)) = self.compiled_entry()
            {
                self.jit_base = self.frames.len();
                self.fill_jit_regs();
                if let Some(status) = host.run_compiled(self, code, block) {
                    if status == crate::compiler::STOP {
                        match self.jit_stop.take() {
                            Some(Err(e)) => return Err(e),
                            Some(Ok(Some(done))) => {
                                return Err(self.callback_ended(done));
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
            }
            if let Step::Done(done) = self.run_simple(host)? {
                return Err(self.callback_ended(done));
            }
        }
        Ok(())
    }

    /// A callback's frames ended the run instead of returning: `vm exit:`
    /// is remembered ([`Vm::exited`]). Answers the callback's failure.
    fn callback_ended(&mut self, done: Completion) -> VmError {
        if let Completion::Exited(code) = done {
            self.exited = Some(code);
        }
        VmError::Malformed("a callback exited")
    }

    /// Whether the loop running now may enter compiled code: compilation on,
    /// and the event loop's turn or an idle callback (see
    /// [`Vm::run_callback_frames`]).
    #[inline]
    fn may_enter_compiled(&self) -> bool {
        self.jit_threshold > 0 && (self.callback_depth == 0 || self.callback_idle)
    }

    /// Sends `selector` (a role) to the current frame's activation with
    /// `args`, as psoup does for #cannotReturn:, #aboutToReturn:through: and
    /// #nonBooleanReceiver:. Lookup ignores access, like DNU.
    fn upcall(
        &mut self,
        selector: Role,
        args: &[Value],
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let _ = host;
        let top = self.ensure_activation(self.frames.len() - 1);
        let sel = self.selector_bytes(self.roles.get(selector))?;
        let mut class = Some(self.class_of(top));
        let mut method = None;
        while let Some(c) = class {
            if let Some(m) = self.method_at(c, &sel)? {
                method = Some(m);
                break;
            }
            class = self.superclass(c)?;
        }
        let method = method.ok_or_else(|| VmError::MissingUpcall(selector.name()))?;
        self.stack.push(top);
        self.stack.extend(args.iter().copied());
        self.activate(method, args.len(), host)
    }

    /// The home method activation of a closure: its defining activation,
    /// followed outward through enclosing closures.
    fn home_of(&self, closure: Value) -> Result<Value, VmError> {
        let nil = self.nil();
        let mut home = self
            .heap
            .closure(closure)
            .ok_or_else(|| VmError::Malformed("closure expected"))?
            .defining();
        for _ in 0..MAX_FRAMES {
            let a = self
                .heap
                .activation(home)
                .ok_or_else(|| VmError::Malformed("activation expected"))?;
            if a.closure() == nil {
                return Ok(home);
            }
            home = self
                .heap
                .closure(a.closure())
                .ok_or_else(|| VmError::Malformed("closure expected"))?
                .defining();
        }
        Err(VmError::Malformed("closure chain too deep"))
    }

    /// `^result` inside a closure: return from the home method, following
    /// psoup's protocol. An intervening ensure: frame gets
    /// #aboutToReturn:through:; a dead home, or a simulation-root (role 27,
    /// or a method marked by `vm markSimulationRoot:`) or callback-dispatch
    /// frame in between, gets #cannotReturn:.
    fn non_local_return(
        &mut self,
        result: Value,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let closure = self.frames.last().expect("a frame").closure;
        let Some(closure) = closure.get() else {
            // In a method frame, ^ is a local return.
            self.local_return(result);
            return Ok(None);
        };
        let home = self.home_of(closure)?;
        let home_serial = self.heap.activation(home).and_then(|a| a.frame());
        let Some(home_serial) = home_serial else {
            return self.upcall(Role::CannotReturnSelector, &[result], host);
        };
        let ensure = self.roles.get(Role::EnsureMethod);
        let blockers = [
            self.roles.get(Role::SimulationRootMethod),
            self.roles.get(Role::CallbackDispatchMethod),
        ];
        let nil = self.nil();
        let top = self.frames.len() - 1;
        for i in (0..top).rev() {
            if self.frames[i].serial == home_serial {
                // In place: no new vector for the frames cut.
                for k in i..self.frames.len() {
                    if let Some(a) = self.frames[k].activation.get() {
                        self.heap.set_activation_frame(a, None);
                    }
                }
                let bp = self.frames[i].bp;
                self.frames.truncate(i);
                self.stack.truncate(bp);
                self.stack.push(result);
                return Ok(None);
            }
            let method = self.frames[i].method;
            if method == ensure && ensure != nil {
                let unwind = self.ensure_activation(i);
                return self.upcall(Role::AboutToReturnThroughSelector, &[result, unwind], host);
            }
            let marked = self.heap.flags(method) & crate::object::SIMULATION_ROOT != 0;
            if marked || blockers.iter().any(|&b| b == method && b != nil) {
                break;
            }
        }
        self.upcall(Role::CannotReturnSelector, &[result], host)
    }

    /// The failure object of `eq:native-failure-reification`: an instance of
    /// the failure class with slots native name, receiver, arguments, reason
    /// and reason argument. No user code runs.
    /// Whether `v` is a value (see [`NativeContext::is_value`]).
    fn is_value(&self, v: Value) -> bool {
        v == self.nil()
            || v == self.roles.get(Role::True)
            || v == self.roles.get(Role::False)
            || self.heap.is_value(v)
    }

    fn new_failure(
        &mut self,
        native: Native,
        receiver: Value,
        args: Vec<Value>,
        reason: Reason,
        host: &mut dyn Host,
    ) -> Value {
        let name = self.new_string(native.name());
        let array_class = self.roles.get(Role::ArrayClass);
        let arguments = self.heap.allocate(
            array_class,
            Space::Actor(self.current as u32),
            Body::Array(args),
        );
        let reason_name = self.new_string(reason.name());
        let reason_argument = {
            let mut ctx = NativeContext {
                heap: &mut self.heap,
                roles: &self.roles,
                host,
                clock: &mut self.clock,
                space: Space::Actor(self.current as u32),
            };
            reason.argument(&mut ctx)
        };
        // The five failure fields are the failure class's own last five
        // slots, after any its superclasses declare (it is normally an
        // Exception subclass).
        let class = self.roles.get(Role::FailureClass);
        let nil = self.nil();
        let total = self.instance_slot_count(class).unwrap_or(5).max(5);
        let mut slots = alloc::vec![nil; total];
        slots[total - 5..].copy_from_slice(&[
            name,
            receiver,
            arguments,
            reason_name,
            reason_argument,
        ]);
        self.heap.allocate(
            class,
            Space::Actor(self.current as u32),
            Body::Regular(slots),
        )
    }

    // ----- Execution -----

    fn invalid(&self) -> VmError {
        let f = self.frames.last().expect("a frame");
        VmError::InvalidBytecode {
            selector: self.method_selector(f.method),
            index: f.ip,
        }
    }

    /// The innermost 24 frames, then, if there are more, "..." and the
    /// outermost 8, still innermost first: each `Class>>selector`, the
    /// receiver's class, so that a recursion says which object recurses,
    /// and the outermost frames say where it began.
    fn stack_exhausted(&self) -> VmError {
        const INNER: usize = 24;
        const OUTER: usize = 8;
        let label = |f: &Frame| {
            alloc::format!(
                "{}>>{}",
                self.class_name_of(f.receiver),
                self.method_selector(f.method)
            )
        };
        let n = self.frames.len();
        let mut top: Vec<String> = self.frames.iter().rev().take(INNER).map(label).collect();
        if n > INNER + OUTER {
            top.push(String::from("..."));
        }
        let rest = n.saturating_sub(INNER).min(OUTER);
        top.extend(self.frames[..rest].iter().rev().map(label));
        VmError::StackExhausted(top)
    }

    /// The name of `value`'s class, or "?".
    fn class_name_of(&self, value: Value) -> String {
        let class = self.class_of(value);
        self.heap
            .behavior(class)
            .and_then(|b| self.heap.string_bytes(b.name()))
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_else(|| String::from("?"))
    }

    fn bad_slot_access(&self, method: Value, receiver: Value) -> VmError {
        VmError::BadSlotAccess {
            selector: self.method_selector(method),
            receiver_class: self.class_name_of(receiver),
        }
    }

    fn method_selector(&self, method: Value) -> String {
        self.heap
            .method(method)
            .and_then(|m| self.heap.string_bytes(m.selector()))
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_else(|| String::from("?"))
    }

    /// Literal `i` of the running frame's method.
    fn literal(&self, i: usize) -> Option<Value> {
        let f = self.frames.last()?;
        self.heap.array_elements(f.literals)?.get(i).copied()
    }

    fn local_return(&mut self, result: Value) -> Step {
        let frame = self.frames.pop().expect("a frame");
        self.retire(&frame);
        self.stack.truncate(frame.bp);
        self.stack.push(result);
        Step::Continue
    }

    fn pop(&mut self) -> Result<Value, VmError> {
        let lp = self.frames.last().expect("a frame").lp;
        if self.stack.len() <= lp {
            return Err(self.invalid());
        }
        Ok(self.stack.pop().expect("checked"))
    }

    fn top(&self) -> Result<Value, VmError> {
        let lp = self.frames.last().expect("a frame").lp;
        if self.stack.len() <= lp {
            return Err(self.invalid());
        }
        Ok(*self.stack.last().expect("checked"))
    }

    fn local_slot(&self, i: usize) -> Result<usize, VmError> {
        let f = self.frames.last().expect("a frame");
        let slot = f.lp + i;
        if slot >= self.stack.len() {
            return Err(self.invalid());
        }
        Ok(slot)
    }

    fn send_by_literal(
        &mut self,
        kind: SendKind,
        selector_index: usize,
        n: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver = self.frames.last().expect("a frame").receiver;
        let selector = self.literal(selector_index).ok_or_else(|| self.invalid())?;
        let available = self.stack.len() - self.frames.last().expect("a frame").lp;
        let needed = if kind == SendKind::Ordinary { n + 1 } else { n };
        if available < needed {
            return Err(self.invalid());
        }
        if kind == SendKind::Ordinary {
            return self.ordinary_send(selector, n, host);
        }
        let mixin = self.frames.last().expect("a frame").mixin;
        let rule = match kind {
            SendKind::SelfSend => Rule::SelfSend,
            SendKind::Super => Rule::Super,
            _ => Rule::ImplicitReceiver,
        };
        self.send(rule, selector, n, receiver, mixin, host)
    }

    fn outer_send(
        &mut self,
        selector_index: usize,
        n: usize,
        depth: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let receiver = self.frames.last().expect("a frame").receiver;
        let selector = self.literal(selector_index).ok_or_else(|| self.invalid())?;
        let mixin = self.frames.last().expect("a frame").mixin;
        self.send(Rule::Outer(depth), selector, n, receiver, mixin, host)
    }

    fn enclosing_object(&self, depth: usize) -> Result<Value, VmError> {
        let f = self.frames.last().expect("a frame");
        let mut receiver = f.receiver;
        let mut mixin = f.mixin;
        for _ in 0..depth {
            let application = self.find_application_of(mixin, self.class_of(receiver))?;
            receiver = self
                .heap
                .behavior(application)
                .expect("class")
                .enclosing_object();
            mixin = self
                .heap
                .mixin(mixin)
                .ok_or_else(|| VmError::Malformed("mixin expected"))?
                .enclosing_mixin();
        }
        Ok(receiver)
    }

    /// A conditional branch. A non-Boolean sends #nonBooleanReceiver: to the
    /// current activation, as psoup does; its answer stays on the stack and
    /// the branch is not taken (the kernel's handler normally raises).
    fn branch_if(
        &mut self,
        condition: bool,
        forward: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        let v = self.pop()?;
        let taken = if v == self.roles.get(Role::True) {
            condition
        } else if v == self.roles.get(Role::False) {
            !condition
        } else {
            return self.upcall(Role::NonBooleanReceiverSelector, &[v], host);
        };
        if taken {
            self.frames.last_mut().expect("a frame").ip += forward;
        }
        Ok(None)
    }

    /// The classes the roots strongly reach (Eastasia design, section
    /// 3.3), with `extra` as one more root, in the order they were made
    /// (each was numbered then): found by a walk, with no collection, so
    /// that the answer does not depend on what a collector has cleared.
    /// Classes only, as psoup's weak sets hold: every metaclass's
    /// superclass is Class, which is not a subclass relation.
    fn reachable_classes(&self, extra: Option<Value>) -> Vec<Value> {
        let mut roots = self.roots();
        roots.extend(extra);
        let mut found: Vec<Value> = self
            .heap
            .canonical_order(&roots, true)
            .into_iter()
            .filter(|&v| self.heap.format(v) == Some(Format::Class))
            .collect();
        found.sort_by_key(|&v| self.heap.creation_number(v));
        found
    }

    // ----- Compiled code (newspeak/EURASIA_COMPILER_DESIGN_2026-11-19.md) -----

    /// Compiles a method at its `threshold`th activation (0: never). Only a
    /// host that installs code ([`Host::install_code`]) should set it.
    pub fn set_jit_threshold(&mut self, threshold: u32) {
        self.jit_threshold = i64::from(threshold);
    }

    /// Whether compiled modules name their function after their method
    /// (`Mixin>>selector`), for profiles; off by default.
    pub fn set_jit_names(&mut self, names: bool) {
        self.jit_names = names;
    }

    /// Counts an activation of `method`, and compiles it at the threshold.
    fn tier_up(&mut self, method: Value, host: &mut dyn Host) {
        let Some(word) = self.heap.method_jit(method) else {
            return;
        };
        if word < 0 {
            return;
        }
        if word + 1 < self.jit_threshold {
            self.heap.set_method_jit(method, word + 1);
            return;
        }
        let code = self
            .heap
            .method(method)
            .expect("a method")
            .bytecode()
            .clone();
        let ok: Vec<bool> = (0..SMALL_INTEGER_FAST_PATHS)
            .map(|k| self.small_integer_native_is(k))
            .collect();
        let compiled = crate::compiler::compile(&code, &|k| ok.get(k) == Some(&true));
        let compiled = compiled.map(|mut c| {
            if self.jit_names {
                let name = self.method_name(method);
                crate::compiler::add_name(&mut c.module, &name);
            }
            c
        });
        match compiled.and_then(|c| host.install_code(&c.module).map(|i| (i, c.entries))) {
            Some((i, entries)) => self.heap.set_method_compiled(method, i, entries.into()),
            None => self.heap.set_method_jit(method, crate::object::JIT_NEVER),
        }
    }

    /// Counts a loop's backward jump, to `target`, against the top frame's
    /// method as an activation is counted (an inlined loop's iterations
    /// are not activations, so a method called once that loops long would
    /// otherwise never compile). Answers whether compiled code can take the
    /// frame over at `target`: a backward jump's target begins a block, and
    /// compiled code is entered at any block's start, so the loop goes on
    /// compiled from its next iteration.
    fn back_edge(&mut self, target: usize, host: &mut dyn Host) -> bool {
        let method = self.frames.last().expect("a frame").method;
        self.tier_up(method, host);
        self.may_enter_compiled()
            && self.frames.last().expect("a frame").code == 0
            && self.heap.compiled_entry(method, target).is_some()
    }

    /// `Mixin>>selector`, for a compiled method's name in profiles.
    fn method_name(&self, method: Value) -> String {
        let text = |v: Value| {
            self.heap.string_bytes(v).map_or(String::from("?"), |b| {
                String::from_utf8_lossy(b).into_owned()
            })
        };
        let Some(m) = self.heap.method(method) else {
            return String::from("?");
        };
        let mixin = self
            .heap
            .mixin(m.mixin())
            .map_or(String::from("?"), |x| text(x.name()));
        alloc::format!("{mixin}>>{}", text(m.selector()))
    }

    /// Counts a closure activation (the top frame) against its method.
    fn tier_up_closure(&mut self, host: &mut dyn Host) {
        if self.jit_threshold > 0 {
            let method = self.frames.last().expect("a frame").method;
            self.tier_up(method, host);
        }
    }

    /// The compiled function of the top frame and its block, if the frame
    /// is at an entry of its compiled method (and no step limit counts
    /// instructions).
    fn compiled_entry(&self) -> Option<(u32, u32)> {
        if self.step_limit.is_some() {
            return None;
        }
        let f = self.frames.last()?;
        if f.code != 0 {
            return None;
        }
        self.heap.compiled_entry(f.method, f.ip)
    }

    /// Continues the run after compiled code answered `status`.
    pub fn continue_after_compiled(
        &mut self,
        status: i32,
        host: &mut dyn Host,
    ) -> Result<Completion, VmError> {
        if status == crate::compiler::STOP {
            match self.jit_stop.take() {
                Some(Err(e)) => return Err(e),
                Some(Ok(Some(c))) => return Ok(c),
                _ => {}
            }
        }
        self.event_loop(host)
    }

    /// For the host: the registers' address, to pass to compiled code.
    pub fn jit_regs(&mut self) -> *mut crate::compiler::Regs {
        &mut *self.jit_regs
    }

    /// The next frame serial (compiled code takes them from the same
    /// register).
    #[inline]
    fn take_serial(&mut self) -> u64 {
        let serial = self.jit_regs.serial;
        self.jit_regs.serial += 1;
        serial
    }

    /// For the host, before compiled code runs (entered, or continuing after
    /// a runtime call): what it needs to push and pop frames itself, the
    /// frames' and inline-cache targets' addresses, the frame count and the
    /// room for frames and Values.
    pub fn jit_publish(&mut self) {
        /// Room for frames that compiled code pushes before it needs the VM.
        const FRAME_ROOM: usize = 64;
        if self.frames.capacity() - self.frames.len() < FRAME_ROOM {
            self.frames.reserve(FRAME_ROOM);
        }
        let r = &mut *self.jit_regs;
        r.frames = self.frames.as_ptr() as usize as u32;
        r.frames_len = self.frames.len() as u32;
        r.frames_cap = self.frames.capacity() as u32;
        r.targets = self.jit_targets.as_ptr() as usize as u32;
        r.closure_targets = self.jit_closure_targets.as_ptr() as usize as u32;
        r.stack_cap = self.stack.capacity() as u32;
        r.jit_base = self.jit_base as u32;
        r.stepping = u32::from(self.step_limit.is_some());
        r.words_len = self.heap.words.len() as u32;
        r.words_cap = self.heap.words.capacity() as u32;
        r.seq = self.heap.allocation_counter();
        r.safepoint_at = self.safepoint_at;
        r.allocated = 0;
    }

    /// For the host, before it enters compiled code (not after each call
    /// from it): what changes only at a collection, after which compiled
    /// code does not go on, or between turns (the actor): the classes and
    /// meta words compiled code allocates with, and the actor's space.
    pub fn jit_publish_constants(&mut self) {
        let space = Space::Actor(self.current as u32);
        let (float, closure, activation) = (
            self.roles.get(Role::FloatClass),
            self.roles.get(Role::ClosureClass),
            self.roles.get(Role::ActivationClass),
        );
        let r = &mut *self.jit_regs;
        r.space = (self.current as u64) << 10;
        r.float_class = float.to_bits();
        r.closure_class = closure.to_bits();
        r.activation_class = activation.to_bits();
        r.closure_meta = crate::object::meta(crate::object::Code::Closure, 0, space, 0).to_bits();
        r.activation_meta =
            crate::object::meta(crate::object::Code::Activation, 0, space, 8).to_bits();
    }

    /// For the host: the arena, to set its length to what compiled code
    /// left (`Regs::words_len`; it allocates past the length, within the
    /// room the VM published), and then [`Vm::adopt_jit_allocation`].
    pub fn arena_for_host(&mut self) -> (&mut Vec<Value>, usize) {
        let n = self.jit_regs.words_len as usize;
        (&mut self.heap.words, n)
    }

    /// For the host, after it set the arena's length: the sequence numbers
    /// and objects compiled code allocated.
    pub fn adopt_jit_allocation(&mut self) {
        let r = &mut *self.jit_regs;
        let (seq, allocated) = (r.seq, r.allocated as usize);
        r.allocated = 0;
        self.heap.adopt_allocation(seq, allocated);
    }

    /// For the host: the frame count compiled code left (see
    /// [`Vm::frames_for_host`]).
    pub fn jit_frames_len(&self) -> usize {
        self.jit_regs.frames_len as usize
    }

    /// For the host: the frames, to set their count to what compiled code
    /// left (`Regs::frames_len`; it writes frames past the count, within the
    /// room [`Vm::jit_publish`] reserved). Frames are plain integers.
    pub fn frames_for_host(&mut self) -> &mut Vec<Frame> {
        &mut self.frames
    }

    /// For the host: the operand stack, to set the height compiled code left
    /// (it writes Values past the height, within the room it reserved).
    pub fn operand_stack(&mut self) -> &mut Vec<Value> {
        &mut self.stack
    }

    /// Sets the registers for the top frame.
    fn fill_jit_regs(&mut self) {
        self.stack.reserve(crate::compiler::HEADROOM);
        let f = self.frames.last().expect("a frame");
        let (literals, literal_count) = self
            .heap
            .array_elements(f.literals)
            .map_or((0, 0), |e| (e.as_ptr() as usize as u32, e.len() as u32));
        let (bp, lp, argc, receiver) = (f.bp, f.lp, f.arg_count, f.receiver);
        let (nil, t, fa) = (
            self.nil(),
            self.roles.get(Role::True),
            self.roles.get(Role::False),
        );
        let due = self.safepoint_due();
        let r = &mut *self.jit_regs;
        r.base = self.stack.as_ptr() as usize as u32;
        r.sp = self.stack.len() as u32;
        r.bp = bp as u32;
        r.lp = lp as u32;
        r.argc = argc as u32;
        r.due = u32::from(due);
        r.literals = literals;
        r.literal_count = literal_count;
        r.arena = self.heap.words.as_ptr() as usize as u32;
        r.bytes = self.heap.bytes.as_ptr() as usize as u32;
        r.boundary = self.heap.boundary as u32;
        r.receiver = receiver.to_bits();
        r.nil = nil.to_bits();
        r.true_ = t.to_bits();
        r.false_ = fa.to_bits();
        r.depth = self.frames.len() as u32;
        r.small_integer = self.roles.get(Role::SmallIntegerClass).to_bits();
    }

    /// Updates the registers after a call that left the top frame as it
    /// was: the stack, the arena (which an allocation may have moved, and
    /// the literals with it), the safepoint.
    fn refresh_jit_regs(&mut self) {
        self.stack.reserve(crate::compiler::HEADROOM);
        let arena = self.heap.words.as_ptr() as usize as u32;
        let due = self.safepoint_due();
        let r = &mut *self.jit_regs;
        r.base = self.stack.as_ptr() as usize as u32;
        r.sp = self.stack.len() as u32;
        r.due = u32::from(due);
        if r.literal_count > 0 {
            r.literals = r.literals.wrapping_sub(r.arena).wrapping_add(arena);
        }
        r.arena = arena;
        r.bytes = self.heap.bytes.as_ptr() as usize as u32;
        r.boundary = self.heap.boundary as u32;
    }

    /// For compiled code: a send from the top frame, whose instruction
    /// continues at `next_ip`; see [`crate::compiler`] for the answer.
    pub fn compiled_send(
        &mut self,
        host: &mut dyn Host,
        rule: i32,
        literal: usize,
        n: usize,
        next_ip: usize,
    ) -> i32 {
        use crate::compiler::{RULE_COMMON, RULE_ORDINARY, RULE_OUTER, RULE_SELF, RULE_SUPER};
        let lookup = match rule {
            RULE_ORDINARY => Some(Rule::Ordinary),
            RULE_SELF => Some(Rule::SelfSend),
            // Super sends are keyed as self sends are: the receiver's class,
            // the frame's mixin.
            RULE_SUPER => Some(Rule::Super),
            RULE_COMMON => None,
            // Outer sends too, by their depth.
            r if r >= RULE_OUTER => Some(Rule::Outer((r - RULE_OUTER) as usize)),
            _ => Some(Rule::ImplicitReceiver),
        };
        // A common send's arity is its selector's (the arithmetic's slow
        // path passes none).
        let n = if rule == RULE_COMMON {
            crate::bytecode::COMMON_SELECTORS
                .get(literal)
                .map_or(n, |&(_, arity)| usize::from(arity))
        } else {
            n
        };
        if rule == RULE_COMMON
            && literal < SMALL_INTEGER_FAST_PATHS
            && let Some(v) = self.small_integer_fast_path(literal)
        {
            let len = self.stack.len();
            self.stack.truncate(len - 2);
            self.stack.push(v);
            // The instruction is done: the frame continues at next_ip, as
            // after any other send. Compiled code that finds a safepoint due
            // after a call hands the frame to the interpreter's loop at the
            // frame's instruction pointer; left at an earlier one, the loop
            // ran the instructions since it again. A safepoint is due here
            // only if it was due when compiled code was entered, which no
            // loop allows since a pending checkpoint stopped counting inside
            // callbacks; before that, every round of a callback did so, a
            // value more on the operand stack each time, until it overflowed
            // (newspeak's EurasiaCallbackSafepointProbe).
            self.frames.last_mut().expect("a frame").ip = next_ip;
            self.jit_regs.ic_kind = 0;
            self.refresh_jit_regs();
            return crate::compiler::DONE;
        }
        let hit = match lookup {
            Some(r) => self.cache_hit(r, literal, n),
            // A common send (SmallInteger's fast path did not apply): an
            // ordinary send of its selector.
            None if rule == RULE_COMMON => {
                self.common_selector(literal).and_then(|(selector, arity)| {
                    self.cache_hit_selector(Rule::Ordinary, selector, arity)
                })
            }
            None => None,
        };
        if let Some((e, key, _)) = &hit
            && let Some(status) = self.direct_call(e, *key, n, next_ip)
        {
            return status;
        }
        let before = self.before_compiled_call();
        self.jit_regs.ic_kind = 0;
        self.frames.last_mut().expect("a frame").ip = next_ip;
        let cached = hit.and_then(|h| self.cached_send(h, n, host));
        let result = match cached {
            Some(r) => r,
            None if rule == RULE_COMMON => self.common_send(literal, host),
            None if rule >= RULE_OUTER => {
                self.outer_send(literal, n, (rule - RULE_OUTER) as usize, host)
            }
            None => {
                let kind = match rule {
                    RULE_ORDINARY => SendKind::Ordinary,
                    RULE_SELF => SendKind::SelfSend,
                    RULE_SUPER => SendKind::Super,
                    _ => SendKind::ImplicitReceiver,
                };
                self.send_by_literal(kind, literal, n, host)
            }
        };
        self.after_compiled_call(before, result, next_ip, false)
    }

    /// The lookup cache's entry for a send of literal `index` by `rule` with
    /// `n` arguments from the top frame, with the send's key (the message
    /// receiver for an ordinary send, else the frame's receiver) and the
    /// frame's receiver.
    #[inline]
    fn cache_hit(&self, rule: Rule, index: usize, n: usize) -> Option<(CacheEntry, Value, Value)> {
        let selector = self.literal(index)?;
        self.cache_hit_selector(rule, selector, n)
    }

    /// [`Vm::cache_hit`], given the selector.
    #[inline]
    fn cache_hit_selector(
        &self,
        rule: Rule,
        selector: Value,
        n: usize,
    ) -> Option<(CacheEntry, Value, Value)> {
        let (receiver, mixin, lp) = {
            let f = self.frames.last()?;
            (f.receiver, f.mixin, f.lp)
        };
        let len = self.stack.len();
        let ordinary = rule == Rule::Ordinary;
        if len < lp + n + usize::from(ordinary) {
            return None;
        }
        let (key, key_mixin) = if ordinary {
            (self.stack[len - 1 - n], self.nil())
        } else {
            (receiver, mixin)
        };
        let class = self.class_of(key);
        let e = self.lookup_cache[cache_index(class, selector, key_mixin, rule)]?;
        if e.class != class
            || e.selector != selector
            || e.mixin != key_mixin
            || e.rule != rule
            || e.dnu
        {
            return None;
        }
        Some((e, key, receiver))
    }

    /// For compiled code: a send that the lookup cache resolves to an
    /// ordinary method already compiled, activated here and entered at its
    /// start ([`CALLEE`](crate::compiler::CALLEE)), without the generic
    /// activation and the checks after it: pushing a frame allocates
    /// nothing, so no collection can intervene. The send's inline cache can
    /// then hold the target ([`crate::compiler::IC_METHOD`]). `None` where
    /// the general path must decide.
    fn direct_call(&mut self, e: &CacheEntry, key: Value, n: usize, next_ip: usize) -> Option<i32> {
        if !self.may_enter_callee() {
            return None;
        }
        let t = e.target;
        if t.header.kind == MethodKind::Native {
            // A closure's `value`: the closure is the message receiver.
            if e.rule != Rule::Ordinary {
                return None;
            }
            let native = t.header.native;
            let target = self.closure_target(key, n);
            let status = self.direct_closure(native, n, next_ip)?;
            if let Some(id) = target {
                let class = self.class_of(key);
                let r = &mut *self.jit_regs;
                r.ic_kind = crate::compiler::IC_CLOSURE;
                r.ic_slot = id;
                r.ic_class = class.to_bits();
            }
            return Some(status);
        }
        if t.header.kind != MethodKind::Ordinary {
            return None;
        }
        let receiver_key = match t.receiver {
            TargetReceiver::Present => 0,
            TargetReceiver::Frame => 1,
            TargetReceiver::Fixed(r) => r.to_bits(),
        };
        let key_bits = (t.method.to_bits(), receiver_key);
        let id = match self.jit_target_index.get(&key_bits) {
            Some(&id) => id as usize,
            None => {
                let (function, _) = self.heap.compiled_start(t.method)?;
                let (literals, mixin) = {
                    let m = self.heap.method(t.method)?;
                    (m.literals(), m.mixin())
                };
                let arena = self.heap.words.as_ptr() as usize;
                let (literal_offset, literal_count) =
                    self.heap.array_elements(literals).map_or((0, 0), |e| {
                        ((e.as_ptr() as usize - arena) as u32, e.len() as u32)
                    });
                let (receiver_kind, fixed) = match t.receiver {
                    TargetReceiver::Present => (0, Value::from_bits(0)),
                    TargetReceiver::Frame => (1, Value::from_bits(0)),
                    TargetReceiver::Fixed(r) => (2, r),
                };
                let entry = TargetEntry {
                    method: t.method,
                    literals,
                    mixin,
                    fixed,
                    function,
                    literal_offset,
                    literal_count,
                    locals: t.header.local_count,
                    args: n as u32,
                    receiver_kind,
                };
                if self.jit_targets.len() >= MAX_JIT_TARGETS {
                    self.frames.last_mut().expect("a frame").ip = next_ip;
                    return Some(self.enter_target(entry));
                }
                self.jit_targets.push(entry);
                let id = self.jit_targets.len() - 1;
                self.jit_target_index.insert(key_bits, id as u32);
                id
            }
        };
        let class = self.class_of(key);
        self.frames.last_mut().expect("a frame").ip = next_ip;
        let status = self.enter_target(self.jit_targets[id]);
        let r = &mut *self.jit_regs;
        r.ic_kind = crate::compiler::IC_METHOD;
        r.ic_slot = id as u32;
        r.ic_class = class.to_bits();
        Some(status)
    }

    /// The index of the closure target for `closure`'s body (taking `n`
    /// arguments, its method compiled), made if need be; `None` if there is
    /// none, or the table is full.
    fn closure_target(&mut self, closure: Value, n: usize) -> Option<u32> {
        let c = self.heap.closure(closure)?;
        if c.num_args() as usize != n {
            return None;
        }
        let (defining, initial_ip) = (c.defining(), c.initial_ip());
        let method = self.heap.activation(defining)?.method();
        let key = (method.to_bits(), initial_ip);
        if let Some(&id) = self.jit_closure_target_index.get(&key) {
            return Some(id);
        }
        if self.jit_closure_targets.len() >= MAX_JIT_TARGETS {
            return None;
        }
        let (function, block) = self.heap.compiled_entry(method, initial_ip as usize)?;
        let (literals, mixin) = {
            let m = self.heap.method(method)?;
            (m.literals(), m.mixin())
        };
        let arena = self.heap.words.as_ptr() as usize;
        let (literal_offset, literal_count) =
            self.heap.array_elements(literals).map_or((0, 0), |e| {
                ((e.as_ptr() as usize - arena) as u32, e.len() as u32)
            });
        self.jit_closure_targets.push(ClosureTarget {
            method,
            literals,
            mixin,
            initial_ip: Value::small_integer(i64::from(initial_ip))?,
            function,
            block,
            literal_offset,
            literal_count,
            args: n as u32,
        });
        let id = (self.jit_closure_targets.len() - 1) as u32;
        self.jit_closure_target_index.insert(key, id);
        Some(id)
    }

    /// The index of the inline-cache target for native method `method` sent
    /// with `n` arguments, its receiver from `receiver`, made if need be
    /// (its function [`NATIVE_FUNCTION`](crate::compiler::NATIVE_FUNCTION):
    /// `call` runs it, compiled code pushes no frame); `None` if the table
    /// is full.
    fn native_target(&mut self, method: Value, n: usize, receiver: TargetReceiver) -> Option<u32> {
        let (receiver_kind, fixed, receiver_key) = match receiver {
            TargetReceiver::Present => (0, Value::from_bits(0), 0),
            TargetReceiver::Frame => (1, Value::from_bits(0), 1),
            TargetReceiver::Fixed(r) => (2, r, r.to_bits()),
        };
        let key = (method.to_bits(), receiver_key);
        if let Some(&id) = self.jit_target_index.get(&key) {
            return Some(id);
        }
        if self.jit_targets.len() >= MAX_JIT_TARGETS {
            return None;
        }
        let nil = self.nil();
        self.jit_targets.push(TargetEntry {
            method,
            literals: nil,
            mixin: nil,
            fixed,
            function: crate::compiler::NATIVE_FUNCTION,
            literal_offset: 0,
            literal_count: 0,
            locals: 0,
            args: n as u32,
            receiver_kind,
        });
        let id = (self.jit_targets.len() - 1) as u32;
        self.jit_target_index.insert(key, id);
        Some(id)
    }

    /// Common selector `k` and its arity.
    #[inline]
    fn common_selector(&self, k: usize) -> Option<(Value, usize)> {
        let table = self.roles.get(Role::CommonSelectors);
        let entries = self.heap.array_elements(table)?;
        let (selector, arity) = (*entries.get(2 * k)?, *entries.get(2 * k + 1)?);
        Some((selector, usize::try_from(arity.as_small_integer()?).ok()?))
    }

    /// For compiled code: a send of `n` arguments to a closure whose method
    /// is compiled, that the lookup cache resolved to `native` (one of
    /// Closure's `value` natives, of arity `n`): the closure's frame pushed
    /// here and entered at its body ([`CALLEE`](crate::compiler::CALLEE)),
    /// as [`Vm::direct_call`] does for methods. `None` where the general
    /// path must decide (the native fails, or tier-up must count).
    fn direct_closure(&mut self, native: u32, n: usize, next_ip: usize) -> Option<i32> {
        let native = Native::from_id(native)?;
        if !matches!(
            native,
            Native::ClosureValue
                | Native::ClosureValue1
                | Native::ClosureValue2
                | Native::ClosureValue3
        ) || native.arity() != n
        {
            return None;
        }
        let closure = self.stack[self.stack.len() - 1 - n];
        let c = self.heap.closure(closure)?;
        if c.num_args() as usize != n {
            return None;
        }
        let (defining, initial_ip) = (c.defining(), c.initial_ip() as usize);
        let (method, receiver) = {
            let a = self.heap.activation(defining)?;
            (a.method(), a.receiver())
        };
        let (literals, mixin) = {
            let m = self.heap.method(method)?;
            (m.literals(), m.mixin())
        };
        let (function, block) = self.heap.compiled_entry(method, initial_ip)?;
        let (literal_address, literal_count) = self
            .heap
            .array_elements(literals)
            .map_or((0, 0), |e| (e.as_ptr() as usize, e.len()));
        self.frames.last_mut().expect("a frame").ip = next_ip;
        // As activate_closure: the copied values are the closure's first
        // locals.
        let base = self.stack.len() - 1 - n;
        let lp = self.stack.len();
        if let Some(c) = self.heap.closure(closure) {
            self.stack.extend(c.copied().iter().copied());
        }
        self.stack.reserve(crate::compiler::HEADROOM);
        let serial = self.take_serial();
        self.frames.push(Frame {
            serial,
            method,
            code: 0,
            literals,
            mixin,
            receiver,
            bp: base,
            arg_count: n,
            lp,
            ip: initial_ip,
            activation: OptValue::NONE,
            closure: Some(closure).into(),
        });
        let depth = self.frames.len();
        let base_address = self.stack.as_ptr() as usize as u32;
        let sp = self.stack.len();
        let r = &mut *self.jit_regs;
        r.base = base_address;
        r.sp = sp as u32;
        r.bp = base as u32;
        r.lp = lp as u32;
        r.argc = n as u32;
        r.literals = literal_address as u32;
        r.literal_count = literal_count as u32;
        r.receiver = receiver.to_bits();
        r.depth = depth as u32;
        r.block = block;
        r.ic_kind = 0;
        Some(crate::compiler::CALLEE + function as i32)
    }

    /// Whether a send may push a compiled callee's frame and answer
    /// [`CALLEE`](crate::compiler::CALLEE): no step limit, room for the
    /// frame, within the host's nesting, no safepoint due.
    #[inline]
    fn may_enter_callee(&self) -> bool {
        /// As in [`Vm::after_compiled_call`].
        const MAX_NESTED: usize = 512;
        let depth = self.frames.len();
        self.step_limit.is_none()
            && depth < MAX_FRAMES
            && (depth + 1).saturating_sub(self.jit_base) < MAX_NESTED
            && !self.safepoint_due()
    }

    /// Activates `t` on the receiver and arguments on top of the stack (the
    /// receiver inserted, if the target's is not the message's) and answers
    /// [`CALLEE`](crate::compiler::CALLEE) for its function, the registers
    /// set for its frame. Only what a frame push changes is set: it
    /// allocates nothing.
    fn enter_target(&mut self, t: TargetEntry) -> i32 {
        let n = t.args as usize;
        match t.receiver() {
            TargetReceiver::Present => {}
            TargetReceiver::Frame => {
                let r = self.frames.last().expect("a frame").receiver;
                self.insert_receiver(r, n);
            }
            TargetReceiver::Fixed(r) => self.insert_receiver(r, n),
        }
        let base = self.stack.len() - 1 - n;
        let receiver = self.stack[base];
        let lp = self.stack.len();
        let nil = self.nil();
        self.stack
            .extend(core::iter::repeat_n(nil, t.locals as usize));
        self.stack.reserve(crate::compiler::HEADROOM);
        let serial = self.take_serial();
        self.frames.push(Frame {
            serial,
            method: t.method,
            code: 0,
            literals: t.literals,
            mixin: t.mixin,
            receiver,
            bp: base,
            arg_count: n,
            lp,
            ip: 0,
            activation: OptValue::NONE,
            closure: OptValue::NONE,
        });
        let depth = self.frames.len();
        let base_address = self.stack.as_ptr() as usize as u32;
        let sp = self.stack.len();
        let r = &mut *self.jit_regs;
        r.base = base_address;
        r.sp = sp as u32;
        r.bp = base as u32;
        r.lp = lp as u32;
        r.argc = n as u32;
        r.literals = r.arena.wrapping_add(t.literal_offset);
        r.literal_count = t.literal_count;
        r.receiver = receiver.to_bits();
        r.depth = depth as u32;
        r.block = 0;
        r.ic_kind = 0;
        crate::compiler::CALLEE + t.function as i32
    }

    /// For compiled code: a send whose inline cache holds `target`
    /// ([`Vm::direct_call`]; a native's, [`Vm::native_target`]) from the top
    /// frame's instruction, which continues at `next`. Where the callee
    /// cannot be entered now, [`MISS`](crate::compiler::MISS): the site
    /// makes the general send.
    pub fn compiled_call(&mut self, host: &mut dyn Host, target: usize, next: usize) -> i32 {
        let Some(&t) = self.jit_targets.get(target) else {
            return crate::compiler::MISS;
        };
        if t.function == crate::compiler::NATIVE_FUNCTION {
            // A native, run here as the general send would.
            let before = self.before_compiled_call();
            self.jit_regs.ic_kind = 0;
            self.frames.last_mut().expect("a frame").ip = next;
            let n = t.args as usize;
            match t.receiver() {
                TargetReceiver::Present => {}
                TargetReceiver::Frame => {
                    let r = self.frames.last().expect("a frame").receiver;
                    self.insert_receiver(r, n);
                }
                TargetReceiver::Fixed(r) => self.insert_receiver(r, n),
            }
            let result = match self.method_header(t.method) {
                Ok(header) => self.activate_with(t.method, header, n, host, None),
                Err(e) => Err(e),
            };
            return self.after_compiled_call(before, result, next, false);
        }
        if !self.may_enter_callee() {
            return crate::compiler::MISS;
        }
        self.frames.last_mut().expect("a frame").ip = next;
        self.enter_target(t)
    }

    /// A send of literal `index` by `rule` with `n` arguments from the top
    /// frame through the lookup cache, as `run_simple` makes it: an accessor
    /// read or written here, any other cached method activated. `None` on a
    /// miss, or where the full send must decide.
    fn cached_send(
        &mut self,
        (e, key, receiver): (CacheEntry, Value, Value),
        n: usize,
        host: &mut dyn Host,
    ) -> Option<Result<Option<Completion>, VmError>> {
        let ordinary = e.rule == Rule::Ordinary;
        let len = self.stack.len();
        let object = match e.target.receiver {
            TargetReceiver::Present => key,
            TargetReceiver::Frame => receiver,
            TargetReceiver::Fixed(r) => r,
        };
        // An accessor of the receiver itself: compiled code's inline cache
        // can hold it (keyed by its class; the mixin is the site's).
        let own = matches!(
            (e.target.receiver, ordinary),
            (TargetReceiver::Present, true) | (TargetReceiver::Frame, false)
        );
        match (e.target.header.kind, n, e.target.slot) {
            (MethodKind::Getter, 0, Some(slot)) => {
                let v = *self.heap.regular_slots(object)?.get(slot)?;
                if ordinary {
                    self.stack[len - 1] = v;
                } else {
                    self.stack.push(v);
                }
                if own {
                    self.jit_cache(object, slot);
                } else if matches!(e.rule, Rule::ImplicitReceiver | Rule::Outer(_))
                    && let TargetReceiver::Fixed(_) = e.target.receiver
                {
                    // An enclosing object's slot: keyed by the frame
                    // receiver's class, as the lookup cache is.
                    self.jit_cache(receiver, slot);
                    let r = &mut *self.jit_regs;
                    r.ic_kind = crate::compiler::IC_OUTER_GETTER;
                    r.ic_object = object.to_bits();
                }
                Some(Ok(None))
            }
            (MethodKind::Setter, 1, Some(slot)) => {
                if self.heap.flags(object) & (FROZEN | VALUE) != 0 {
                    return None;
                }
                let value = self.stack[len - 1];
                *self.heap.regular_slots_mut(object)?.get_mut(slot)? = value;
                if ordinary {
                    self.stack.pop();
                } else {
                    self.stack[len - 1] = object;
                }
                if own {
                    self.jit_cache(object, slot);
                }
                Some(Ok(None))
            }
            (MethodKind::ReturnSelf, _, _) if own => {
                let t = e.target;
                if let TargetReceiver::Frame = t.receiver {
                    self.insert_receiver(receiver, n);
                }
                let result = self.activate_with(t.method, t.header, n, host, t.slot);
                let class = self.class_of(object);
                let r = &mut *self.jit_regs;
                r.ic_kind = crate::compiler::IC_RETURN_SELF;
                r.ic_class = class.to_bits();
                Some(result)
            }
            (MethodKind::Native, _, _) if own => {
                use crate::compiler::{
                    IC_AT, IC_AT_PUT, IC_BIT_AND, IC_BIT_OR, IC_BIT_XOR, IC_BYTES_AT, IC_IDENTICAL,
                    IC_SIZE,
                };
                use crate::object::Format;
                let format = self.heap.format(object);
                let bytes = matches!(format, Some(Format::Bytes | Format::String));
                let array = format == Some(Format::Array);
                let small = object.is_small_integer();
                let float = format == Some(Format::Float);
                // For the allocating kinds: the slot count and the meta word
                // (for the first actor's space: compiled code adds the
                // current one's).
                let mut new_shape = (0, 0);
                let kind = match (Native::from_id(e.target.header.native), n) {
                    (Some(Native::ClassBasicNew), 0) => {
                        match natives::basic_new_regular(&self.heap, &self.roles, object) {
                            Some((slots, flags)) if slots <= 1 << 16 => {
                                let m = crate::object::meta(
                                    crate::object::Code::Regular,
                                    flags,
                                    Space::Actor(0),
                                    slots,
                                );
                                new_shape = (slots as u32, m.to_bits());
                                crate::compiler::IC_BASIC_NEW
                            }
                            _ => 0,
                        }
                    }
                    (Some(Native::IndexedNew), 1) if object == self.roles.get(Role::ArrayClass) => {
                        let m =
                            crate::object::meta(crate::object::Code::Array, 0, Space::Actor(0), 0);
                        new_shape = (0, m.to_bits());
                        crate::compiler::IC_NEW_ARRAY
                    }
                    (Some(Native::IndexedSize), 0) if array || bytes => IC_SIZE,
                    (Some(Native::IndexedAt), 1) if array => IC_AT,
                    (Some(Native::IndexedAt), 1) if bytes => IC_BYTES_AT,
                    (Some(Native::IndexedAtPut), 2) if array => IC_AT_PUT,
                    (Some(Native::ObjectIdentical), 1) => IC_IDENTICAL,
                    (Some(Native::IntegerBitAnd), 1) if small => IC_BIT_AND,
                    (Some(Native::IntegerBitOr), 1) if small => IC_BIT_OR,
                    (Some(Native::IntegerBitXor), 1) if small => IC_BIT_XOR,
                    (Some(Native::IntegerLess), 1) if small || float => crate::compiler::IC_LT,
                    (Some(Native::IntegerGreater), 1) if small || float => crate::compiler::IC_GT,
                    (Some(Native::IntegerLessEqual), 1) if small || float => crate::compiler::IC_LE,
                    (Some(Native::IntegerGreaterEqual), 1) if small || float => {
                        crate::compiler::IC_GE
                    }
                    _ => 0,
                };
                let t = e.target;
                // Another native: the inline cache can hold it as a target
                // that `call` runs directly.
                let native = if kind == 0 {
                    self.native_target(t.method, n, t.receiver)
                } else {
                    None
                };
                let class = self.class_of(object);
                if let TargetReceiver::Frame = t.receiver {
                    self.insert_receiver(receiver, n);
                }
                let result = self.activate_with(t.method, t.header, n, host, t.slot);
                let r = &mut *self.jit_regs;
                if kind != 0 {
                    r.ic_kind = kind;
                    r.ic_class = class.to_bits();
                    r.ic_slot = new_shape.0;
                    r.ic_object = new_shape.1;
                } else if let Some(id) = native {
                    r.ic_kind = crate::compiler::IC_METHOD;
                    r.ic_slot = id;
                    r.ic_class = class.to_bits();
                }
                Some(result)
            }
            _ => {
                let t = e.target;
                match t.receiver {
                    TargetReceiver::Present => {}
                    TargetReceiver::Frame => self.insert_receiver(receiver, n),
                    TargetReceiver::Fixed(r) => self.insert_receiver(r, n),
                }
                Some(self.activate_with(t.method, t.header, n, host, t.slot))
            }
        }
    }

    /// For compiled code: the top frame's instruction at `ip`, as the
    /// interpreter runs it; see [`crate::compiler`] for the answer.
    pub fn compiled_step(&mut self, host: &mut dyn Host, ip: usize) -> i32 {
        let before = self.before_compiled_call();
        self.frames.last_mut().expect("a frame").ip = ip;
        let (expected, returns) = {
            let code = self.top_code();
            let o = code.get(ip).copied().unwrap_or(0);
            let len = instruction_length(o);
            let expected = if o == op::PUSH_CLOSURE && ip + 4 <= code.len() {
                ip + len + u16::from_le_bytes([code[ip + 2], code[ip + 3]]) as usize
            } else {
                ip + len
            };
            (expected, (171..=175).contains(&o))
        };
        let result = self.step(host).map(|s| match s {
            Step::Continue => None,
            Step::Done(c) => Some(c),
        });
        self.after_compiled_call(before, result, expected, returns)
    }

    /// What [`Vm::after_compiled_call`] compares with: the frame count, the
    /// top frame's serial and the collection count.
    fn before_compiled_call(&self) -> (usize, u64, u64) {
        let serial = self.frames.last().expect("a frame").serial;
        (self.frames.len(), serial, self.collections())
    }

    /// The answer to compiled code for a call into the runtime that ended
    /// with `result`, the frames as `before` was: the instruction completed
    /// ([`DONE`](crate::compiler::DONE)), the frame returned
    /// ([`RETURNED`](crate::compiler::RETURNED)), a compiled callee's frame
    /// is on top, at an entry ([`CALLEE`](crate::compiler::CALLEE) plus its
    /// function; its block in `jit_block`), or the interpreter continues
    /// ([`INTERPRET`](crate::compiler::INTERPRET)) or the run stops
    /// ([`STOP`](crate::compiler::STOP)). Compiled code holds Values in its
    /// own locals, so after a collection it does not go on: the interpreter
    /// gives the frame back at its next entry. Compiled code goes on only
    /// where it expects: after the instruction, at `expected` (an activation
    /// native can move a frame, or cut frames back), and with a return or
    /// non-local return only after a return instruction (`returns`).
    fn after_compiled_call(
        &mut self,
        (depth, serial, collections): (usize, u64, u64),
        result: Result<Option<Completion>, VmError>,
        expected: usize,
        returns: bool,
    ) -> i32 {
        use crate::compiler::{CALLEE, DONE, INTERPRET, RETURNED, STOP, UNWOUND};
        /// Compiled callees nested in the host's stack, at most.
        const MAX_NESTED: usize = 512;
        match result {
            Err(e) => {
                self.jit_stop = Some(Err(e));
                return STOP;
            }
            Ok(Some(c)) => {
                self.jit_stop = Some(Ok(Some(c)));
                return STOP;
            }
            Ok(None) => {}
        }
        if self.collections() != collections {
            return INTERPRET;
        }
        let len = self.frames.len();
        if len == depth && self.frames[len - 1].serial == serial {
            if self.frames[len - 1].ip != expected {
                return INTERPRET;
            }
            self.refresh_jit_regs();
            DONE
        } else if !returns && len < depth {
            INTERPRET
        } else if len + 1 == depth {
            self.jit_regs.ic_kind = 0;
            if len > 0 {
                self.refresh_after_return();
            }
            RETURNED
        } else if len == depth + 1
            && self.frames[depth - 1].serial == serial
            && self.frames[depth - 1].ip == expected
            && len.saturating_sub(self.jit_base) < MAX_NESTED
            && !self.safepoint_due()
            && let Some((code, block)) = self.compiled_entry()
        {
            self.jit_regs.block = block;
            self.fill_jit_regs();
            CALLEE + code as i32
        } else if returns && len + 1 < depth && len >= self.jit_base && len > 0 {
            // A non-local return to a frame that compiled code holds (every
            // frame from the one the host entered up is a compiled call).
            self.jit_regs.ic_kind = 0;
            self.refresh_after_return();
            UNWOUND
        } else {
            INTERPRET
        }
    }

    /// Offers compiled code's inline cache the accessor of `object`'s class
    /// at `slot`.
    fn jit_cache(&mut self, object: Value, slot: usize) {
        let class = self.class_of(object);
        let r = &mut *self.jit_regs;
        r.ic_kind = crate::compiler::IC_ACCESSOR;
        r.ic_slot = slot as u32;
        r.ic_class = class.to_bits();
    }

    /// For compiled code: [`crate::compiler::TICK`] backward jumps of the top
    /// frame, the next at `ip`, counted against the interrupt poll. When
    /// the poll is due, the interpreter's loop takes it.
    pub fn compiled_tick(&mut self, ip: usize) -> i32 {
        let tick = crate::compiler::TICK as u32;
        if self.interrupt_countdown > tick + 1 {
            self.interrupt_countdown -= tick;
            self.refresh_jit_regs();
            crate::compiler::DONE
        } else {
            self.interrupt_countdown = 1;
            self.frames.last_mut().expect("a frame").ip = ip;
            crate::compiler::INTERPRET
        }
    }

    /// For compiled code: the local return of `value` from the top frame.
    pub fn compiled_return(&mut self, value: Value) -> i32 {
        self.local_return(value);
        // The caller's send did not hit an accessor (its callee's last send
        // may have).
        self.jit_regs.ic_kind = 0;
        if !self.frames.is_empty() {
            self.refresh_after_return();
        }
        crate::compiler::DONE
    }

    /// Updates the registers after the top frame returned (or a non-local
    /// return cut frames) to a frame that compiled code holds, which keeps
    /// its layout, receiver and literals in its own locals: only the
    /// stack, the arena, the safepoint and the depth change. A frame the
    /// interpreter continues needs none; compiled code entered anew is
    /// given every register ([`Vm::fill_jit_regs`]).
    fn refresh_after_return(&mut self) {
        self.refresh_jit_regs();
        self.jit_regs.depth = self.frames.len() as u32;
    }

    /// For compiled code: the non-local return of `value` by the top frame
    /// (a closure's), whose instruction continues at `next` (where an
    /// upcall, `cannotReturn:` or `aboutToReturn:through:`, leaves it), as
    /// the interpreter makes it without the generic step; see
    /// [`crate::compiler`] for the answer.
    pub fn compiled_nlr(&mut self, host: &mut dyn Host, value: Value, next: usize) -> i32 {
        let before = self.before_compiled_call();
        self.frames.last_mut().expect("a frame").ip = next;
        let result = self.non_local_return(value, host);
        self.after_compiled_call(before, result, next, true)
    }

    /// For compiled code: the top frame's closure push at `ip`, as the
    /// interpreter makes it, without the generic step; compiled code goes
    /// on past the closure's body. The allocation collects nothing (that
    /// waits for a safepoint, which compiled code takes after the call).
    pub fn compiled_closure(&mut self, ip: usize) -> i32 {
        let (copied_count, num_args, after, ok) = {
            let f = self.frames.last().expect("a frame");
            let code = self.frame_code(f);
            match code.get(ip..ip + 4) {
                Some(&[op::PUSH_CLOSURE, b1, b2, b3]) => {
                    let copied_count = (b1 >> 4) as usize;
                    let length = u16::from_le_bytes([b2, b3]) as usize;
                    let next = ip + 4;
                    let ok = self.stack.len() >= f.lp + copied_count && next + length <= code.len();
                    (copied_count, u32::from(b1 & 15), next + length, ok)
                }
                _ => (0, 0, 0, false),
            }
        };
        if !ok {
            // The interpreter's error.
            self.frames.last_mut().expect("a frame").ip = ip;
            return crate::compiler::INTERPRET;
        }
        let top = self.frames.len() - 1;
        let defining = self.ensure_activation(top);
        let class = self.roles.get(Role::ClosureClass);
        let from = self.stack.len() - copied_count;
        let closure = self.heap.allocate_closure(
            class,
            Space::Actor(self.current as u32),
            defining,
            (ip + 4) as u32,
            num_args,
            &self.stack[from..],
        );
        self.stack.truncate(from);
        self.stack.push(closure);
        self.frames.last_mut().expect("a frame").ip = after;
        self.jit_regs.ic_kind = 0;
        self.refresh_jit_regs();
        crate::compiler::DONE
    }

    /// For compiled code: the interpreter continues the top frame at `ip`.
    pub fn compiled_interpret(&mut self, ip: usize) -> i32 {
        self.frames.last_mut().expect("a frame").ip = ip;
        crate::compiler::INTERPRET
    }

    /// For compiled code: whether the event loop has a safepoint due.
    pub fn safepoint_due(&self) -> bool {
        self.heap.allocation_counter() >= self.safepoint_at || self.heap.pressure
    }

    /// Runs instructions of the current frame, from its instruction, with
    /// the instruction pointer and the code in locals: the simple ones
    /// (pushes, stores, branches, SmallInteger arithmetic) here, and the
    /// first other one by [`Vm::step`], after writing the instruction
    /// pointer back. Anything out of the ordinary in a simple one (an index
    /// out of range, a non-Boolean condition) also goes to `step`, which
    /// does what it always did, errors included.
    ///
    /// The event loop's checks before an instruction still hold for each:
    /// no simple instruction allocates, so no collection or checkpoint can
    /// come due between two of them, and the interrupt countdown is counted
    /// down for every instruction, returning to the event loop before the
    /// one at which it polls the host.
    #[inline(always)]
    fn run_simple(&mut self, host: &mut dyn Host) -> Result<Step, VmError> {
        // The event loop has done its checks for the first instruction.
        let mut first = true;
        loop {
            let (code, mut ip, bp, lp, arg_count, receiver, mixin) = {
                let f = self.frames.last().expect("a frame");
                (
                    self.frame_code(f).clone(),
                    f.ip,
                    f.bp,
                    f.lp,
                    f.arg_count,
                    f.receiver,
                    f.mixin,
                )
            };
            let (nil, t, fl) = (
                self.nil(),
                self.roles.get(Role::True),
                self.roles.get(Role::False),
            );
            let code_len = code.len();
            let exit = loop {
                if !first {
                    // The event loop's countdown for this instruction; at the
                    // one that polls, let the event loop run it.
                    if self.interrupt_countdown == 1 {
                        break Exit::Polls;
                    }
                    self.interrupt_countdown -= 1;
                }
                first = false;
                let len = self.stack.len();
                if ip >= code_len {
                    break Exit::Step;
                }
                let opcode = code[ip];
                let ilen = instruction_length(opcode);
                if ip + ilen > code_len {
                    break Exit::Step;
                }
                let next = ip + ilen;
                let b1 = if ilen > 1 { code[ip + 1] } else { 0 };
                let b2 = if ilen > 2 { code[ip + 2] } else { 0 };
                let wide = u16::from_le_bytes([b1, b2]) as usize;
                match opcode {
                    0..=15 => match next.checked_sub((opcode & 15) as usize) {
                        Some(target) => {
                            ip = target;
                            if self.jit_threshold > 0 && self.back_edge(target, host) {
                                break Exit::Entry;
                            }
                        }
                        None => break Exit::Step,
                    },
                    16..=31 => ip = next + (opcode & 15) as usize,
                    op::BRANCH_BACK => match next.checked_sub(wide) {
                        Some(target) => {
                            ip = target;
                            if self.jit_threshold > 0 && self.back_edge(target, host) {
                                break Exit::Entry;
                            }
                        }
                        None => break Exit::Step,
                    },
                    op::BRANCH => ip = next + wide,
                    32..=63 | op::BRANCH_IF_TRUE | op::BRANCH_IF_FALSE => {
                        if len <= lp {
                            break Exit::Step;
                        }
                        let v = self.stack[len - 1];
                        let condition = matches!(opcode, 32..=47 | op::BRANCH_IF_TRUE);
                        let taken = if v == t {
                            condition
                        } else if v == fl {
                            !condition
                        } else {
                            break Exit::Step;
                        };
                        self.stack.pop();
                        let forward = if opcode < 64 {
                            (opcode & 15) as usize
                        } else {
                            wide
                        };
                        ip = if taken { next + forward } else { next };
                    }
                    112..=119 | op::PUSH_PARAMETER => {
                        let p = if opcode == op::PUSH_PARAMETER {
                            b1 as usize
                        } else {
                            (opcode & 7) as usize
                        };
                        if p == 0 || p > arg_count || bp + 1 + (arg_count - p) >= len {
                            break Exit::Step;
                        }
                        self.stack.push(self.stack[bp + 1 + (arg_count - p)]);
                        ip = next;
                    }
                    120..=127 | op::PUSH_LOCAL => {
                        let i = if opcode == op::PUSH_LOCAL {
                            b1 as usize
                        } else {
                            (opcode & 7) as usize
                        };
                        if lp + i >= len {
                            break Exit::Step;
                        }
                        self.stack.push(self.stack[lp + i]);
                        ip = next;
                    }
                    128..=135 | op::POP_INTO_LOCAL => {
                        let i = if opcode == op::POP_INTO_LOCAL {
                            b1 as usize
                        } else {
                            (opcode & 7) as usize
                        };
                        // `step` checks the slot before popping; a slot at the
                        // top is left to it as well.
                        if lp + i + 1 >= len || len <= lp {
                            break Exit::Step;
                        }
                        let v = self.stack[len - 1];
                        self.stack.pop();
                        self.stack[lp + i] = v;
                        ip = next;
                    }
                    136..=143 | op::STORE_INTO_LOCAL => {
                        let i = if opcode == op::STORE_INTO_LOCAL {
                            b1 as usize
                        } else {
                            (opcode & 7) as usize
                        };
                        if lp + i >= len || len <= lp {
                            break Exit::Step;
                        }
                        self.stack[lp + i] = self.stack[len - 1];
                        ip = next;
                    }
                    144..=151 | op::PUSH_LITERAL => {
                        let i = if opcode == op::PUSH_LITERAL {
                            wide
                        } else {
                            (opcode & 7) as usize
                        };
                        let Some(v) = self.literal(i) else {
                            break Exit::Step;
                        };
                        self.stack.push(v);
                        ip = next;
                    }
                    op::PUSH_NIL => {
                        self.stack.push(nil);
                        ip = next;
                    }
                    op::PUSH_FALSE => {
                        self.stack.push(fl);
                        ip = next;
                    }
                    op::PUSH_TRUE => {
                        self.stack.push(t);
                        ip = next;
                    }
                    op::PUSH_SELF => {
                        self.stack.push(receiver);
                        ip = next;
                    }
                    op::PUSH_MIXIN => {
                        self.stack.push(mixin);
                        ip = next;
                    }
                    op::POP => {
                        if len <= lp {
                            break Exit::Step;
                        }
                        self.stack.pop();
                        ip = next;
                    }
                    op::DUP => {
                        if len <= lp {
                            break Exit::Step;
                        }
                        self.stack.push(self.stack[len - 1]);
                        ip = next;
                    }
                    160..=163 => {
                        self.stack
                            .push(Value::small_integer(i64::from(opcode) - 161).expect("small"));
                        ip = next;
                    }
                    op::PUSH_INTEGER => {
                        let n = i16::from_le_bytes([b1, b2]);
                        self.stack
                            .push(Value::small_integer(n.into()).expect("small"));
                        ip = next;
                    }
                    // A send whose cached method is an accessor with a known
                    // slot: the slot is read or written here, without the
                    // send path (EURASIA_PERFORMANCE_2026-11-19.md section
                    // 12). Anything else, a miss included, goes to `step`.
                    64..=111
                    | 176..=207
                    | op::ORDINARY_SEND
                    | op::SELF_SEND
                    | op::IMPLICIT_RECEIVER_SEND => {
                        // SmallInteger arithmetic and comparisons first.
                        if (176..=189).contains(&opcode)
                            && len >= lp + 2
                            && let (Some(a), Some(b)) = (
                                self.stack[len - 2].as_small_integer(),
                                self.stack[len - 1].as_small_integer(),
                            )
                            && let Some(v) = self.small_integer_op((opcode - 176) as usize, a, b)
                        {
                            self.stack.pop();
                            self.stack[len - 2] = v;
                            ip = next;
                            continue;
                        }
                        let short = |kind: Rule| {
                            (
                                kind,
                                Some((opcode & 7) as usize),
                                ((opcode >> 3) & 1) as usize,
                            )
                        };
                        let (rule, index, n) = match opcode {
                            64..=79 => short(Rule::Ordinary),
                            80..=95 => short(Rule::SelfSend),
                            96..=111 => short(Rule::ImplicitReceiver),
                            176..=207 => (Rule::Ordinary, None, 0),
                            _ => {
                                let rule = match opcode {
                                    op::ORDINARY_SEND => Rule::Ordinary,
                                    op::SELF_SEND => Rule::SelfSend,
                                    _ => Rule::ImplicitReceiver,
                                };
                                (
                                    rule,
                                    Some(b1 as usize | ((b2 as usize & 0x0f) << 8)),
                                    (b2 >> 4) as usize,
                                )
                            }
                        };
                        // A common send's selector and arity are in the table.
                        let (selector, n) = match index {
                            Some(i) => match self.literal(i) {
                                Some(sel) => (sel, n),
                                None => break Exit::Step,
                            },
                            None => {
                                let k = (opcode - 176) as usize;
                                let table = self.roles.get(Role::CommonSelectors);
                                match self.heap.array_elements(table).and_then(|e| {
                                    Some((*e.get(2 * k)?, e.get(2 * k + 1)?.as_small_integer()?))
                                }) {
                                    Some((sel, arity)) if arity >= 0 => (sel, arity as usize),
                                    _ => break Exit::Step,
                                }
                            }
                        };
                        let ordinary = rule == Rule::Ordinary;
                        if len < lp + n + usize::from(ordinary) {
                            break Exit::Step;
                        }
                        let (key, key_mixin) = if ordinary {
                            (self.stack[len - 1 - n], nil)
                        } else {
                            (receiver, mixin)
                        };
                        let class = self.class_of(key);
                        let Some(e) =
                            self.lookup_cache[cache_index(class, selector, key_mixin, rule)]
                        else {
                            break Exit::Step;
                        };
                        if e.class != class
                            || e.selector != selector
                            || e.mixin != key_mixin
                            || e.rule != rule
                            || e.dnu
                        {
                            break Exit::Step;
                        }
                        let slot = e.target.slot;
                        let object = match e.target.receiver {
                            TargetReceiver::Present => key,
                            TargetReceiver::Frame => receiver,
                            TargetReceiver::Fixed(r) => r,
                        };
                        match (e.target.header.kind, n, slot) {
                            (MethodKind::Getter, 0, Some(slot)) => {
                                let Some(&v) =
                                    self.heap.regular_slots(object).and_then(|s| s.get(slot))
                                else {
                                    break Exit::Step;
                                };
                                if ordinary {
                                    self.stack[len - 1] = v;
                                } else {
                                    self.stack.push(v);
                                }
                            }
                            (MethodKind::Setter, 1, Some(slot)) => {
                                // A frozen object or a value: `step`, which refuses
                                // or checks the value.
                                if self.heap.flags(object) & (FROZEN | VALUE) != 0 {
                                    break Exit::Step;
                                }
                                let value = self.stack[len - 1];
                                let Some(s) = self
                                    .heap
                                    .regular_slots_mut(object)
                                    .and_then(|s| s.get_mut(slot))
                                else {
                                    break Exit::Step;
                                };
                                *s = value;
                                // The answer is the receiver.
                                if ordinary {
                                    self.stack.pop();
                                } else {
                                    self.stack[len - 1] = object;
                                }
                            }
                            // Any other method the cache found: the send, from here
                            // (what `step` would do, without looking it up again).
                            _ => {
                                let t = e.target;
                                self.frames.last_mut().expect("a frame").ip = next;
                                match t.receiver {
                                    TargetReceiver::Present => {}
                                    TargetReceiver::Frame => self.insert_receiver(receiver, n),
                                    TargetReceiver::Fixed(r) => self.insert_receiver(r, n),
                                }
                                break Exit::Sent(
                                    self.activate_with(t.method, t.header, n, host, t.slot)?,
                                );
                            }
                        }
                        ip = next;
                    }
                    _ => break Exit::Step,
                }
            };
            match exit {
                // The event loop polls, or enters the compiled code.
                Exit::Polls | Exit::Entry => {
                    self.frames.last_mut().expect("a frame").ip = ip;
                    return Ok(Step::Continue);
                }
                // Any other instruction, by `step`.
                Exit::Step => {
                    self.frames.last_mut().expect("a frame").ip = ip;
                    if let Step::Done(done) = self.step(host)? {
                        return Ok(Step::Done(done));
                    }
                }
                Exit::Sent(Some(done)) => return Ok(Step::Done(done)),
                Exit::Sent(None) => {}
            }
            // The event loop's checks for the next instruction: back to it
            // when it has something to do (no frame left, a collection or
            // checkpoint that can be due, the countdown's poll); otherwise
            // count the instruction down here and go on.
            if self.frames.is_empty()
                || self.heap.allocation_counter() >= self.safepoint_at
                || self.heap.pressure
                || self.interrupt_countdown == 1
                || (self.may_enter_compiled() && self.compiled_entry().is_some())
            {
                return Ok(Step::Continue);
            }
            self.interrupt_countdown -= 1;
            first = true;
        }
    }

    #[inline(always)]
    fn step(&mut self, host: &mut dyn Host) -> Result<Step, VmError> {
        let (ip, bytes) = {
            let f = self.frames.last().expect("a frame");
            let (code, ip) = (self.frame_code(f), f.ip);
            let Some(&first) = code.get(ip) else {
                return Err(self.invalid());
            };
            let len = instruction_length(first);
            if ip + len > code.len() {
                return Err(self.invalid());
            }
            let mut b = [0u8; 4];
            b[..len].copy_from_slice(&code[ip..ip + len]);
            (ip, b)
        };
        let opcode = bytes[0];
        let next = ip + instruction_length(opcode);
        self.frames.last_mut().expect("a frame").ip = next;
        let wide = || u16::from_le_bytes([bytes[1], bytes[2]]) as usize;
        let ext_selector = || bytes[1] as usize | ((bytes[2] as usize & 0x0f) << 8);
        let ext_args = || (bytes[2] >> 4) as usize;
        let sent = match opcode {
            0..=15 => {
                let target = next
                    .checked_sub((opcode & 15) as usize)
                    .ok_or_else(|| self.invalid())?;
                self.frames.last_mut().expect("a frame").ip = target;
                if self.jit_threshold > 0 {
                    self.back_edge(target, host);
                }
                None
            }
            16..=31 => {
                self.frames.last_mut().expect("a frame").ip += (opcode & 15) as usize;
                None
            }
            32..=47 => self.branch_if(true, (opcode & 15) as usize, host)?,
            48..=63 => self.branch_if(false, (opcode & 15) as usize, host)?,
            64..=111 => {
                let kind = match opcode {
                    64..=79 => SendKind::Ordinary,
                    80..=95 => SendKind::SelfSend,
                    _ => SendKind::ImplicitReceiver,
                };
                self.send_by_literal(
                    kind,
                    (opcode & 7) as usize,
                    ((opcode >> 3) & 1) as usize,
                    host,
                )?
            }
            112..=119 => {
                let p = (opcode & 7) as usize;
                self.push_parameter(p)?;
                None
            }
            120..=127 => {
                let slot = self.local_slot((opcode & 7) as usize)?;
                self.stack.push(self.stack[slot]);
                None
            }
            128..=135 => {
                let slot = self.local_slot((opcode & 7) as usize)?;
                let v = self.pop()?;
                self.stack[slot] = v;
                None
            }
            136..=143 => {
                let slot = self.local_slot((opcode & 7) as usize)?;
                self.stack[slot] = self.top()?;
                None
            }
            144..=151 => {
                let v = self
                    .literal((opcode & 7) as usize)
                    .ok_or_else(|| self.invalid())?;
                self.stack.push(v);
                None
            }
            op::PUSH_NIL => {
                self.stack.push(self.nil());
                None
            }
            op::PUSH_FALSE => {
                self.stack.push(self.roles.get(Role::False));
                None
            }
            op::PUSH_TRUE => {
                self.stack.push(self.roles.get(Role::True));
                None
            }
            op::PUSH_SELF => {
                let r = self.frames.last().expect("a frame").receiver;
                self.stack.push(r);
                None
            }
            op::PUSH_MIXIN => {
                let mixin = self.frames.last().expect("a frame").mixin;
                self.stack.push(mixin);
                None
            }
            op::POP => {
                self.pop()?;
                None
            }
            op::DUP => {
                let v = self.top()?;
                self.stack.push(v);
                None
            }
            160..=163 => {
                self.stack
                    .push(Value::small_integer(i64::from(opcode) - 161).expect("small"));
                None
            }
            op::RETURN_NIL => return Ok(self.local_return(self.nil())),
            op::RETURN_FALSE => return Ok(self.local_return(self.roles.get(Role::False))),
            op::RETURN_TRUE => return Ok(self.local_return(self.roles.get(Role::True))),
            op::RETURN_SELF => {
                let r = self.frames.last().expect("a frame").receiver;
                return Ok(self.local_return(r));
            }
            op::RETURN_TOP => {
                let v = self.pop()?;
                return Ok(self.local_return(v));
            }
            171..=175 => {
                let result = match opcode {
                    171 => self.nil(),
                    172 => self.roles.get(Role::False),
                    173 => self.roles.get(Role::True),
                    174 => self.frames.last().expect("a frame").receiver,
                    _ => self.pop()?,
                };
                self.non_local_return(result, host)?
            }
            176..=207 if let Some(v) = self.small_integer_fast_path((opcode - 176) as usize) => {
                let len = self.stack.len();
                self.stack.truncate(len - 2);
                self.stack.push(v);
                None
            }
            176..=207 => self.common_send((opcode - 176) as usize, host)?,
            op::PUSH_NEW_ARRAY => {
                let nil = self.nil();
                let class = self.roles.get(Role::ArrayClass);
                let a = self.heap.allocate_array_of(
                    class,
                    Space::Actor(self.current as u32),
                    false,
                    bytes[1] as usize,
                    nil,
                );
                self.stack.push(a);
                None
            }
            op::PUSH_NEW_ARRAY_WITH_ELEMENTS => {
                let n = bytes[1] as usize;
                if self.stack.len() - self.frames.last().expect("a frame").lp < n {
                    return Err(self.invalid());
                }
                let elements = self.stack.split_off(self.stack.len() - n);
                let class = self.roles.get(Role::ArrayClass);
                let a = self.heap.allocate(
                    class,
                    Space::Actor(self.current as u32),
                    Body::Array(elements),
                );
                self.stack.push(a);
                None
            }
            op::PUSH_PARAMETER => {
                self.push_parameter(bytes[1] as usize)?;
                None
            }
            op::PUSH_LOCAL => {
                let slot = self.local_slot(bytes[1] as usize)?;
                self.stack.push(self.stack[slot]);
                None
            }
            op::POP_INTO_LOCAL => {
                let slot = self.local_slot(bytes[1] as usize)?;
                let v = self.pop()?;
                self.stack[slot] = v;
                None
            }
            op::STORE_INTO_LOCAL => {
                let slot = self.local_slot(bytes[1] as usize)?;
                self.stack[slot] = self.top()?;
                None
            }
            op::PUSH_ENCLOSING_OBJECT => {
                let v = self.enclosing_object(bytes[1] as usize)?;
                self.stack.push(v);
                None
            }
            op::EVENTUAL_SEND => {
                // `r <-: sel args` is `messageLoop eventualSendTo: r
                // selector: sel arguments: {args}` (V5 spec, opcode 239).
                let index = bytes[1] as usize | (((bytes[2] & 15) as usize) << 8);
                let n = (bytes[2] >> 4) as usize;
                let selector = self.literal(index).ok_or_else(|| self.invalid())?;
                if self.stack.len() < self.frames.last().expect("a frame").lp + n + 1 {
                    return Err(self.invalid());
                }
                let args = self.stack.split_off(self.stack.len() - n);
                let receiver = self.pop()?;
                let array_class = self.roles.get(Role::ArrayClass);
                let array = self.heap.allocate(
                    array_class,
                    Space::Actor(self.current as u32),
                    Body::Array(args),
                );
                // The running actor's own loop.
                let message_loop = self
                    .actors
                    .get(self.current)
                    .map_or_else(|| self.roles.get(Role::MessageLoop), |a| a.message_loop);
                self.stack.extend([message_loop, receiver, selector, array]);
                let send = self.symbol("eventualSendTo:selector:arguments:");
                self.ordinary_send(send, 3, host)?
            }
            op::BRANCH_BACK => {
                let target = next.checked_sub(wide()).ok_or_else(|| self.invalid())?;
                self.frames.last_mut().expect("a frame").ip = target;
                if self.jit_threshold > 0 {
                    self.back_edge(target, host);
                }
                None
            }
            op::BRANCH => {
                self.frames.last_mut().expect("a frame").ip += wide();
                None
            }
            op::BRANCH_IF_TRUE => self.branch_if(true, wide(), host)?,
            op::BRANCH_IF_FALSE => self.branch_if(false, wide(), host)?,
            op::PUSH_INDIRECT_LOCAL
            | op::POP_INTO_INDIRECT_LOCAL
            | op::STORE_INTO_INDIRECT_LOCAL => {
                let slot = self.local_slot(bytes[2] as usize)?;
                let vector = self.stack[slot];
                let index = bytes[1] as usize;
                let value = match opcode {
                    op::PUSH_INDIRECT_LOCAL => None,
                    op::POP_INTO_INDIRECT_LOCAL => Some(self.pop()?),
                    _ => Some(self.top()?),
                };
                let frozen = value.is_some() && self.heap.flags(vector) & FROZEN != 0;
                let ok = match self.heap.array_elements_mut(vector) {
                    Some(elements) if index < elements.len() => match value {
                        None => {
                            let v = elements[index];
                            self.stack.push(v);
                            true
                        }
                        Some(_) if frozen => false,
                        Some(v) => {
                            elements[index] = v;
                            true
                        }
                    },
                    _ => false,
                };
                if !ok {
                    return Err(self.invalid());
                }
                None
            }
            op::PUSH_LITERAL => {
                let v = self.literal(wide()).ok_or_else(|| self.invalid())?;
                self.stack.push(v);
                None
            }
            op::PUSH_INTEGER => {
                let n = i16::from_le_bytes([bytes[1], bytes[2]]);
                self.stack
                    .push(Value::small_integer(n.into()).expect("small"));
                None
            }
            op::ORDINARY_SEND => {
                self.send_by_literal(SendKind::Ordinary, ext_selector(), ext_args(), host)?
            }
            op::SELF_SEND => {
                self.send_by_literal(SendKind::SelfSend, ext_selector(), ext_args(), host)?
            }
            op::SUPER_SEND => {
                self.send_by_literal(SendKind::Super, ext_selector(), ext_args(), host)?
            }
            op::IMPLICIT_RECEIVER_SEND => {
                self.send_by_literal(SendKind::ImplicitReceiver, ext_selector(), ext_args(), host)?
            }
            op::OUTER_SEND => {
                self.outer_send(ext_selector(), ext_args(), bytes[3] as usize, host)?
            }
            op::PUSH_CLOSURE => {
                let copied_count = (bytes[1] >> 4) as usize;
                let num_args = u32::from(bytes[1] & 15);
                let length = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
                let code_len = self.top_code().len();
                if self.stack.len() - self.frames.last().expect("a frame").lp < copied_count
                    || next + length > code_len
                {
                    return Err(self.invalid());
                }
                let top = self.frames.len() - 1;
                let defining = self.ensure_activation(top);
                let class = self.roles.get(Role::ClosureClass);
                let from = self.stack.len() - copied_count;
                let closure = self.heap.allocate_closure(
                    class,
                    Space::Actor(self.current as u32),
                    defining,
                    next as u32,
                    num_args,
                    &self.stack[from..],
                );
                self.stack.truncate(from);
                self.stack.push(closure);
                self.frames.last_mut().expect("a frame").ip = next + length;
                None
            }
            _ => return Err(self.invalid()),
        };
        Ok(match sent {
            Some(done) => Step::Done(done),
            None => Step::Continue,
        })
    }

    /// A send of common selector `k` (SmallInteger fast paths first).
    fn common_send(
        &mut self,
        k: usize,
        host: &mut dyn Host,
    ) -> Result<Option<Completion>, VmError> {
        if let Some(v) = self.small_integer_fast_path(k) {
            let len = self.stack.len();
            self.stack.truncate(len - 2);
            self.stack.push(v);
            return Ok(None);
        }
        let table = self.roles.get(Role::CommonSelectors);
        let entries = self
            .heap
            .array_elements(table)
            .ok_or_else(|| VmError::Malformed("common selectors must be an Array"))?;
        let (Some(&selector), Some(&arity)) = (entries.get(2 * k), entries.get(2 * k + 1)) else {
            return Err(VmError::Malformed("common-selector table too short"));
        };
        let n = arity
            .as_small_integer()
            .and_then(|a| usize::try_from(a).ok())
            .ok_or_else(|| VmError::Malformed("common-selector arity"))?;
        if self.stack.len() - self.frames.last().expect("a frame").lp < n + 1 {
            return Err(self.invalid());
        }
        self.ordinary_send(selector, n, host)
    }

    fn push_parameter(&mut self, p: usize) -> Result<(), VmError> {
        let f = self.frames.last().expect("a frame");
        if p == 0 || p > f.arg_count {
            return Err(self.invalid());
        }
        let v = self.stack[f.bp + 1 + (f.arg_count - p)];
        self.stack.push(v);
        Ok(())
    }
}

/// The owner of a released expat's tombstone (`vm releaseExpat:`): no
/// actor, so a call through it answers [`HostError::Dead`].
pub const RELEASED_EXPAT: u32 = u32::MAX;

/// The owner of a free expat slot, one the host dropped
/// ([`Host::dropped_expats`]): no actor, and its number is given out again.
pub const FREE_EXPAT: u32 = u32::MAX - 1;

impl HostCallbacks for Vm {
    /// A callback (design doc section 4). With a turn on the stack it is a
    /// sub-step of that turn, which only the expat's owning actor may run:
    /// from another actor's turn the call becomes a message to the owner and
    /// the host gets `undefined`. With no turn on the stack it starts a turn
    /// in the owning actor, whose message loop then drains the sends it
    /// queued.
    fn callback(
        &mut self,
        host: &mut dyn Host,
        expat: u32,
        args: &[HostValue],
    ) -> Result<HostValue, HostError> {
        let Some(&(closure, owner)) = self
            .expats
            .get(expat as usize)
            .filter(|&&(_, owner)| owner < FREE_EXPAT)
        else {
            return Err(HostError::Dead);
        };
        if let Some(e) = &self.exhausted {
            return Err(HostError::Raised(alloc::format!("callback failed: {e}")));
        }
        if self.callback_depth >= MAX_CALLBACK_NESTING {
            return Err(HostError::Raised(String::from(
                "callbacks nested too deeply (exhausted: nesting)",
            )));
        }
        // The program exited in a callback: no more of it runs.
        if self.exited.is_some() {
            return Ok(HostValue::Undefined);
        }
        let in_turn = !self.frames.is_empty();
        let space = Space::Actor(owner);
        let arity = self
            .heap
            .closure(closure)
            .map_or(0, |c| c.num_args() as usize);
        let mut values: Vec<Value> = args
            .iter()
            .take(arity)
            .map(|a| self.marshal_in(a.clone(), space))
            .collect();
        values.resize(arity, self.nil());
        let array_class = self.roles.get(Role::ArrayClass);
        let arguments = self.heap.allocate(array_class, space, Body::Array(values));
        if in_turn && owner as usize != self.current {
            let selector = self.symbol("valueWithArguments:");
            let nil = self.nil();
            let packet = self.heap.allocate(
                array_class,
                space,
                Body::Array(alloc::vec![closure, selector, nil, arguments]),
            );
            self.actors[owner as usize].mailbox.push_back(packet);
            return Ok(HostValue::Undefined);
        }
        if !in_turn {
            self.current = owner as usize;
        }
        self.callback_depth += 1;
        let outcome = self.run_callback(closure, arguments, host);
        self.callback_depth -= 1;
        if self.exited.is_some() {
            return Ok(HostValue::Undefined);
        }
        // A checkpoint asked for in the callback (saveImage:) waited for its
        // end (next_safepoint): the event loop takes it at its next safepoint.
        if self.callback_depth == 0 && self.checkpoint_due() {
            self.safepoint_at = 0;
        }
        if !in_turn {
            self.actors[owner as usize].poked = true;
        }
        match outcome {
            Ok((true, result)) => self.marshal_out(result, 0).map_err(|_| {
                HostError::Raised(String::from(
                    "the callback answered an object that cannot cross to the host",
                ))
            }),
            Ok((false, description)) => {
                let text = self
                    .heap
                    .string_bytes(description)
                    .and_then(|b| core::str::from_utf8(b).ok())
                    .unwrap_or("an exception");
                Err(HostError::Raised(alloc::format!("callback failed: {text}")))
            }
            Err(e) => Err(HostError::Raised(alloc::format!("callback failed: {e}"))),
        }
    }
}
