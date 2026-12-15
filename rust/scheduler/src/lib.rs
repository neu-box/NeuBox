//! Scheduling policy for NeuBox.
//!
//! This crate contains the bounded trial-window policy, blocked-head
//! arbitration, and deterministic NUMA-aware card selection.  The Python layer
//! keeps queue orchestration, locking, entry mapping, and topology discovery,
//! and reaches this crate through a small versioned C ABI.

#![deny(unsafe_code)]

pub mod arbitration;
#[allow(unsafe_code)]
pub mod ffi;
pub mod model;
pub mod selection;
pub mod window;
