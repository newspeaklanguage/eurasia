// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.

//! The host interface.
//!
//! Everything nondeterministic or external reaches the VM through [`Host`]:
//! these are the *input* and *output* effects of the kernel layer
//! (`kernel-semantics.tex`, section 13.3), which replay logs and feeds back.
//! The trait lives in the core because natives call it; host implementations
//! live in `eurasia-native` and `eurasia-web`. Calls, callbacks and expats
//! (operation list, section 10) come with the web host in M5.

/// A value crossing to or from the host (operation list, section 10): the
/// bilingual values by value, anything else as a host reference, an index
/// into the host's table of objects. Reference 0 is the host's `undefined`
/// and 1 its global object.
#[derive(Clone, Debug, PartialEq)]
pub enum HostValue {
    /// JavaScript `undefined`, which arrives in Newspeak as an Alien.
    Undefined,
    /// `null`, which arrives as nil.
    Null,
    /// A Boolean.
    Bool(bool),
    /// A number. Integral numbers of magnitude at most 2^53 arrive as
    /// Integers, others as Floats.
    Number(f64),
    /// A string.
    String(alloc::string::String),
    /// Any other host object: an index into the host's table.
    Ref(u32),
    /// An integer beyond 2^53 in magnitude, exactly (Eastasia's FFI design,
    /// section 4): native hosts have 64-bit integers that a Number would
    /// round. Within 2^53 an integer crosses as a [`HostValue::Number`]
    /// still. The web host takes none and makes none.
    Integer(i64),
    /// To the host only: a Newspeak closure as a host-callable function, by
    /// its index in the VM's expat table. Calling it calls
    /// [`HostCallbacks::callback`].
    Expat(u32),
    /// Bytes, copied. To the host, a ByteArray, which arrives as a new byte
    /// buffer (JavaScript: a `Uint8Array`); from the host, as any
    /// operation's answer, and it arrives as a new ByteArray. The web host
    /// answers bytes only for [`HostOp::Bytes`], since its typed arrays
    /// are often live views; a native host may answer them for a call
    /// whose answer is bytes by nature.
    Bytes(alloc::vec::Vec<u8>),
}

/// Calling back into the VM from the host (design doc section 4). The host
/// gets this during a host operation, for callbacks that arrive while the
/// operation runs (sub-steps of the current turn); a host whose event loop
/// calls an expat while the VM is idle calls the VM's own implementation.
pub trait HostCallbacks {
    /// Runs expat `expat` with `args` and answers its result. Extra
    /// arguments are dropped and missing ones are nil. An exception in the
    /// callback, a non-local return out of it, too deep a nesting, or a dead
    /// expat fail it, and the host caller sees a host exception.
    fn callback(
        &mut self,
        host: &mut dyn Host,
        expat: u32,
        args: &[HostValue],
    ) -> Result<HostValue, HostError>;
}

/// The reference to the host's global object.
pub const HOST_GLOBAL: u32 = 1;

/// A host-object operation (operation list, section 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOp {
    /// `receiver[args[0]]`.
    Get,
    /// `receiver[args[0]] = args[1]`.
    Set,
    /// `delete receiver[args[0]]`.
    Delete,
    /// `args[0] in receiver`.
    Has,
    /// `receiver[args[0]](args[1..])`, with `this` the receiver.
    Call,
    /// `receiver(args..)`: the receiver is a function.
    Apply,
    /// `new receiver(args..)`.
    New,
    /// `receiver instanceof args[0]`.
    InstanceOf,
    /// The bytes the receiver holds, copied, as [`HostValue::Bytes`]: for
    /// JavaScript, those of an `ArrayBuffer`, a typed array or a
    /// `DataView` (the range it views). Anything else raises. No arguments.
    Bytes,
}

/// Why a host operation failed.
#[derive(Clone, Debug, PartialEq)]
pub enum HostError {
    /// This host has no host objects (the command line, before a native FFI).
    Unsupported,
    /// The host raised; its description of the exception.
    Raised(alloc::string::String),
    /// The reference names no host object.
    Dead,
}

/// What happened to weak references at a **clearing point** (Eastasia
/// design, section 3.2): an input, because what a collector finds
/// unreachable, and when, is its own business.
///
/// Weak references clear and ephemerons are mourned only at clearing
/// points: an explicit collection (`vm garbageCollect`), and the first
/// safepoint at which the allocation counter has advanced by the budget
/// the clearing point before announced (`next`). Where the points are is
/// therefore the same in a recording and its replay; what is cleared at
/// each is in the log. Between them a VM may collect as it likes, clearing
/// nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Clearing {
    /// What was cleared: the hash number of a WeakArray and the index of an
    /// element that became nil, or the hash number of an Ephemeron and
    /// [`MOURNED`] (its key, value and finalizer became nil). WeakArrays
    /// and Ephemerons are numbered when they are made.
    pub cleared: alloc::vec::Vec<(u64, u32)>,
    /// The allocations from this clearing point to the next scheduled one.
    pub next: u64,
    /// The expats the host dropped before this clearing point
    /// ([`Host::dropped_expats`]), which the VM freed before collecting:
    /// an input, since what they kept alive may then be cleared.
    pub dropped: alloc::vec::Vec<u32>,
}

/// In [`Clearing::cleared`], in place of an index: the ephemeron was
/// mourned.
pub const MOURNED: u32 = u32::MAX;

/// The program's monotonic clock (`vm monotonicNanos`, and the timers the
/// program sets by it): the host's clock, shifted so that time goes on
/// across a restore into a new host, whose clock starts where it likes.
/// A checkpoint saves the shift and the last reading the program has seen;
/// a restore into a new host ([`crate::Vm::restored_into_new_host`]) sets
/// the shift so that the new host's first reading is that last one. Pending
/// timers then come due after the delays they had left. Until a restore the
/// shift is 0, so a recording logs what the program read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Clock {
    /// Program time minus host time, in nanoseconds.
    pub shift: i64,
    /// The latest program time the VM has read (0: none yet).
    pub last: u64,
}

impl Clock {
    /// Program time for host time `host`.
    pub fn program(&self, host: u64) -> u64 {
        (i128::from(host) + i128::from(self.shift)).clamp(0, i128::from(u64::MAX)) as u64
    }

    /// Host time for program time `program` (a wakeup handed to the host).
    pub fn host(&self, program: u64) -> u64 {
        (i128::from(program) - i128::from(self.shift)).clamp(0, i128::from(u64::MAX)) as u64
    }

    /// Reads the clock: the host's, in program time.
    pub fn now(&mut self, host: &mut dyn Host) -> u64 {
        let t = self.program(host.monotonic_nanos());
        self.last = self.last.max(t);
        t
    }

    /// In a new host: from its reading `host` on, program time goes on from
    /// [`Clock::last`].
    pub fn restart(&mut self, host: u64) {
        let shift = i128::from(self.last) - i128::from(host);
        self.shift = shift.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    }
}

/// The services a host provides to the VM.
pub trait Host {
    /// Output (`vm print:`): send a line of text to the host's console.
    fn print(&mut self, text: &str);

    /// Input (`vm monotonicNanos`): a monotonic clock in nanoseconds.
    fn monotonic_nanos(&mut self) -> u64;

    /// Input (`vm utcNanos`): wall-clock time in nanoseconds since the epoch.
    fn utc_nanos(&mut self) -> i64;

    /// Input (`vm randomBytes:`): fill `buffer` with host entropy.
    fn random_bytes(&mut self, buffer: &mut [u8]);

    /// Waits until the monotonic clock reaches `nanos` (the next timer), or
    /// an event arrives. The default does not wait: the event loop then
    /// polls the clock, which is correct but busy.
    fn wait_until(&mut self, nanos: u64) {
        let _ = nanos;
    }

    /// Runs compiled function `code` from entry block `block` for `vm` (the
    /// top frame at that entry, its registers set), as the host does for
    /// [`crate::Completion::Compiled`], and answers its status for
    /// [`crate::Vm::continue_after_compiled`]'s handling; `None` where the
    /// host runs no compiled code (the default), and the VM interprets.
    /// The VM uses it to run compiled code inside a callback.
    fn run_compiled(&mut self, vm: &mut crate::Vm, code: u32, block: u32) -> Option<i32> {
        let _ = (vm, code, block);
        None
    }

    /// Whether [`Host::wait_until`] may block. A host that cannot (the
    /// browser's, whose event loop must keep running) answers false: the VM
    /// then returns [`crate::Completion::Waiting`] instead of waiting.
    fn blocks(&self) -> bool {
        true
    }

    /// Input and output (operation list, section 10): a host-object
    /// operation on the object `receiver` refers to. Callbacks into the VM
    /// while it runs go through `callbacks`. The default host has none.
    fn host_operation(
        &mut self,
        op: HostOp,
        receiver: u32,
        args: &[HostValue],
        callbacks: &mut dyn HostCallbacks,
    ) -> Result<HostValue, HostError> {
        let _ = (op, receiver, args, callbacks);
        Err(HostError::Unsupported)
    }

    /// Output (M7): a checkpoint, as snapshot bytes the VM can be restored
    /// from. The VM makes one only when [`Host::wants_checkpoints`].
    fn checkpoint(&mut self, bytes: alloc::vec::Vec<u8>) {
        let _ = bytes;
    }

    /// Output (`saveImage:`): the program asked for its image to be saved
    /// under `name`, and `bytes` is that image, a checkpoint taken at the
    /// next safepoint. The host keeps it as it sees fit (the web host hands
    /// it to the page); the program is told only that the image was handed
    /// over, so that the outcome is not an input. The default keeps nothing.
    fn save_image(&mut self, name: &str, bytes: alloc::vec::Vec<u8>) {
        let _ = (name, bytes);
    }

    /// Output (`deliverImage:named:`): the program made a genesis image
    /// (`genesisImageFrom:replacing:keepingSources:`) and hands it over to be
    /// kept as `name`. The web host hands it to the page, which runs genesis
    /// on it and keeps the base image with the saved images (build and deploy
    /// design, section 2.5). As with `save_image`, the program is told only
    /// that the image was handed over; the default keeps nothing.
    fn deliver_image(&mut self, name: &str, bytes: &[u8]) {
        let _ = (name, bytes);
    }

    /// Asked at every clearing point at which the VM's collector decides,
    /// before it collects (expat lifetime design, section 4): the expats
    /// the host can no longer enter through, because whatever it had that
    /// named them is gone (on the web, the wrapper function was collected).
    /// The VM frees them, and may give their numbers out again, so a host
    /// must never name a number it reported. A recording logs them in the
    /// clearing ([`Clearing::dropped`]); a replay takes them from there,
    /// and is not asked. The default (a host that never lets go) answers
    /// none.
    fn dropped_expats(&mut self) -> alloc::vec::Vec<u32> {
        alloc::vec::Vec::new()
    }

    /// Asked at every clearing point: what to clear there, if this host
    /// says ([`Clearing`]). A replaying host answers from its log; any
    /// other host leaves it to the VM's collector (the default).
    fn weak_clearing(&mut self) -> Option<Clearing> {
        None
    }

    /// Told at every clearing point at which the VM's collector decided:
    /// what it cleared. A recording host logs it; the default ignores it.
    fn weak_cleared(&mut self, clearing: &Clearing) {
        let _ = clearing;
    }

    /// Output, not logged (Eastasia's FFI design, section 6): at a clearing
    /// point, the host references that no Alien holds any more, among those
    /// the VM was given since the last such report. The host may free them
    /// and give their numbers out again. Reference numbers are opaque to the
    /// program, which never observes this, so a recording does not log it
    /// and a replay does not make it. A VM need not report at all; Eurasia
    /// reports after a full collection. The default ignores it.
    fn released(&mut self, references: &[u32]) {
        let _ = references;
    }

    /// Output, not logged (expat lifetime design, section 5.3): after a full
    /// clearing point, the expats that only the host holds, in groups, each
    /// with the references (`(expats, references)`) that nothing but the
    /// group's expats reaches. Until the next report the host may hold those
    /// references weakly, but only while it holds the group's expats: it
    /// must keep a group's referenced objects alive as long as it can still
    /// enter through one of the group's expats, and hold them strongly again
    /// before it does. Each report replaces the last; an empty one means
    /// everything strongly (the VM sends one before `vm allInstancesOf:`,
    /// which can reach anything). The program never observes this, so a
    /// recording does not log it and a replay does not make it. A VM need
    /// not report at all. The default ignores it.
    fn host_held(&mut self, groups: &[(alloc::vec::Vec<u32>, alloc::vec::Vec<u32>)]) {
        let _ = groups;
    }

    /// Whether this host keeps checkpoints (a recording or replaying host).
    fn wants_checkpoints(&self) -> bool {
        false
    }

    /// `vm logPosition`: the position in this host's input log, if it has
    /// one.
    fn log_position(&self) -> Option<u64> {
        None
    }

    /// Whether the VM should stop (a replay that diverged); the event loop
    /// asks now and then and stops with [`crate::VmError::Interrupted`].
    fn interrupted(&self) -> bool {
        false
    }

    /// Installs a module the baseline compiler made
    /// ([`crate::compiler`]) and answers the index of its function in the
    /// VM's function table; `None` (the default) when this host does not
    /// run compiled code.
    fn install_code(&mut self, module: &[u8]) -> Option<u32> {
        let _ = module;
        None
    }

    /// Input (`vm hostDescription`): a short description of the host.
    fn description(&self) -> &str;

    /// Output (`vm writeBytes:toFile:`): write `bytes` to the file `path`.
    /// An interim host operation until the FFI (M5) makes file I/O a library;
    /// hosts without files keep the default, which refuses.
    fn write_file(&mut self, path: &str, bytes: &[u8]) -> Result<(), alloc::string::String> {
        let _ = (path, bytes);
        Err(alloc::string::String::from("this host has no files"))
    }

    /// Input (`vm readFile:`): the contents of the file `path`.
    fn read_file(&mut self, path: &str) -> Result<alloc::vec::Vec<u8>, alloc::string::String> {
        let _ = path;
        Err(alloc::string::String::from("this host has no files"))
    }
}

#[cfg(test)]
mod tests {
    use super::Clock;

    #[test]
    fn a_restarted_clock_goes_on_from_its_last_reading() {
        // An image saved after an hour, restored into a host whose clock
        // starts at 5 ms: program time goes on from the hour, and a wakeup
        // 200 ms after it is 200 ms after the new host's start.
        let hour = 3_600_000_000_000;
        let mut clock = Clock {
            shift: 0,
            last: hour,
        };
        clock.restart(5_000_000);
        assert_eq!(clock.program(5_000_000), hour);
        assert_eq!(clock.host(hour + 200_000_000), 205_000_000);
        // A host whose clock is ahead of the saved one: the shift is negative.
        let mut clock = Clock {
            shift: 0,
            last: 1_000,
        };
        clock.restart(hour);
        assert_eq!(clock.shift, 1_000 - hour as i64);
        assert_eq!(clock.program(hour + 10), 1_010);
        assert_eq!(clock.host(1_010), hour + 10);
    }
}
