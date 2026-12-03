// Copyright (c) 2026-2027, Gilad Bracha. All rights reserved. Use of this source
// code is governed by a BSD-style license that can be found in the LICENSE file.

//! Moments: a log replayed to one of its top-level events, and the VM there
//! taken as a checkpoint (time travel, tier 1;
//! `newspeak/EURASIA_TIME_TRAVEL_DESIGN_2026-11-30.md`, section 6). A host
//! restoring the checkpoint goes on live from that moment: `eurasia
//! --replay LOG --to P --live` on the command line, a new page in the
//! browser.
//!
//! Here, not in `eurasia-core`, because the moment is written as a snapshot.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use eurasia_core::replay::{Divergence, Log, ReplayReport, replay_to};
use eurasia_core::{StopRule, Vm};

use crate::{read_checkpoint, write_image};

/// A moment of a log.
pub struct Moment {
    /// The checkpoint at the moment: a snapshot with a machine section,
    /// which a restore into a new host continues.
    pub image: Vec<u8>,
    /// The checkpoint the replay started from.
    pub from: u32,
    /// What the replay did.
    pub report: ReplayReport,
}

/// Why there is no moment.
#[derive(Debug)]
pub enum MomentError {
    /// The position is not one a replay can stop at ([`Log::check_stop`]),
    /// or the log keeps no checkpoint before it, or the checkpoint asked
    /// for is not in the log.
    Position(String),
    /// The checkpoint could not be loaded.
    Load(String),
    /// The replay differed from the log before the moment.
    Diverged(Box<Divergence>),
}

impl core::fmt::Display for MomentError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MomentError::Position(why) | MomentError::Load(why) => f.write_str(why),
            MomentError::Diverged(d) => write!(
                f,
                "the replay diverged at log position {}:\n  recorded: {}\n  replayed: {}",
                d.position, d.expected, d.found
            ),
        }
    }
}

/// Replays `log` to position `to`, from checkpoint `from` (by default the
/// last one at or before `to`), and takes the moment. `gc_stress` and
/// `echo` are as for a VM and [`replay_to`].
pub fn moment(
    log: &Log,
    to: u64,
    from: Option<u32>,
    gc_stress: Option<u64>,
    echo: Option<fn(&str)>,
) -> Result<Moment, MomentError> {
    log.check_stop(to).map_err(MomentError::Position)?;
    let k = match from {
        Some(k) => k,
        None => log.checkpoint_before(to).ok_or_else(|| {
            MomentError::Position(format!("the log keeps no checkpoint before position {to}"))
        })?,
    };
    let (bytes, position) = log
        .checkpoint(k)
        .ok_or_else(|| MomentError::Position(format!("the log has no checkpoint {k}")))?;
    let (heap, roles, machine) =
        read_checkpoint(bytes).map_err(|e| MomentError::Load(format!("checkpoint {k}: {e}")))?;
    let restored = machine.is_some();
    let mut vm = match machine {
        Some(state) => Vm::restore(heap, roles, state),
        None => Vm::new(heap, roles),
    };
    vm.set_snapshot_writer(write_image);
    vm.set_gc_stress(gc_stress);
    let report = replay_to(&mut vm, log, position, restored, Some(to), echo);
    if let Some(d) = report.divergence.clone() {
        return Err(MomentError::Diverged(Box::new(d)));
    }
    let (heap, roles, state) = vm.checkpoint_image();
    Ok(Moment {
        image: write_image(&heap, &roles, Some(&state)),
        from: k,
        report,
    })
}

/// Where a replay stopped (time travel, tier 2;
/// `newspeak/EURASIA_TIME_TRAVEL_DESIGN_2026-11-30.md`, section 7).
pub struct Stop {
    /// The moment, a checkpoint with the stopped thread's frames; `None`
    /// when the log ended before the stop.
    pub image: Option<Vec<u8>>,
    /// The allocation counter there: with the log position, the moment's
    /// time.
    pub allocation: u64,
    /// The log position there.
    pub position: u64,
    /// The allocation count at each hit of the rule's selector, up to the
    /// stop.
    pub hits: Vec<u64>,
    /// The checkpoint the replay started from: the log's first, so that
    /// hits are numbered from the same place every time.
    pub from: u32,
}

/// Replays `log` from its first checkpoint until `rule` stops it, or to the
/// log's end. A host restoring the moment, then
/// [`eurasia_core::Vm::stop_for_debugger`], has the stopped thread for its
/// debugger.
pub fn stop(
    log: &Log,
    rule: StopRule,
    gc_stress: Option<u64>,
    echo: Option<fn(&str)>,
) -> Result<Stop, MomentError> {
    let k = log.first_checkpoint;
    let (bytes, position) = log
        .checkpoint(k)
        .ok_or_else(|| MomentError::Position(String::from("the log has no checkpoint")))?;
    let (heap, roles, machine) =
        read_checkpoint(bytes).map_err(|e| MomentError::Load(format!("checkpoint {k}: {e}")))?;
    let restored = machine.is_some();
    let mut vm = match machine {
        Some(state) => Vm::restore(heap, roles, state),
        None => Vm::new(heap, roles),
    };
    vm.set_snapshot_writer(write_image);
    vm.set_gc_stress(gc_stress);
    vm.set_stop_rule(Some(rule));
    let report = replay_to(&mut vm, log, position, restored, None, echo);
    if let Some(d) = report.divergence {
        return Err(MomentError::Diverged(Box::new(d)));
    }
    Ok(Stop {
        image: vm.take_stopped(),
        allocation: vm.allocations(),
        position: report.position,
        hits: vm.stop_hits().to_vec(),
        from: k,
    })
}
