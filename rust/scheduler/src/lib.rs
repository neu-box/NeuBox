//! Scheduling policy for NeuBox.
//!
//! This crate contains the bounded trial-window policy, blocked-head
//! arbitration, and deterministic NUMA-aware card selection.
//! Production callers use these modules directly. The C ABI is opt-in and
//! only exercised by the legacy Python compatibility tests.

#![deny(unsafe_code)]

pub mod arbitration;
#[cfg(feature = "reference-ffi")]
#[allow(unsafe_code)]
pub mod ffi;
pub mod model;
pub mod selection;
pub mod window;
