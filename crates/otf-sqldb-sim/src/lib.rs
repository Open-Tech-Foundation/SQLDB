//! Crash simulation and fault injection for storage engines.
//!
//! A [`Log`] is what an engine did to its files. [`Log::image`] cuts the power
//! at one point of it and gives back the files as a disk could have left them:
//! writes that were never synced may be lost, reordered or torn. A test then
//! opens that image and checks that everything committed is there.
//!
//! The log comes from [`trace::parse`], for a program run under `strace`, or
//! from an adapter such as [`SimStorage`]. Every choice comes from a seed, so a
//! failure can be replayed.

#![forbid(unsafe_code)]

mod crash;
mod disk;
mod fault;
mod rng;
pub mod trace;

#[cfg(feature = "storage")]
pub mod contract;
#[cfg(feature = "storage")]
mod storage;

pub use crash::{Cut, Failed, power_cuts};
pub use disk::{Disk, FileId, Files, Log, Loss, Op, SECTOR};
pub use fault::{Fault, Faults, Kind, Repeat};
pub use rng::Rng;
#[cfg(feature = "storage")]
pub use storage::SimStorage;
