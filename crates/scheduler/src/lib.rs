//! Scheduling policy for NeuBox.
//!
//! This crate contains the bounded trial-window policy, blocked-head
//! arbitration, preemption planning, and deterministic NUMA-aware card selection.

#![deny(unsafe_code)]

pub mod arbitration;
pub mod model;
pub mod preemption;
pub mod selection;
pub mod window;
