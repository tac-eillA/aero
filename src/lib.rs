//! Core library for aero.
//!
//! The binary and integration tests share the production graph, store, and
//! agent modules through this crate so tests do not compile them a second time.

pub mod agent;
pub mod design;
pub mod disk;
pub mod gesture;
pub mod graph;
pub mod icons;
pub mod store;

pub mod canvases;
pub mod capture;
pub mod private_temp;
pub mod proposal;
pub mod recording;
pub mod speech;
pub mod workflow;
