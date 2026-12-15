//! Core of freedive: everything that does not touch a real screen, keyboard or network.

pub mod action;
pub mod audio;
pub mod diff;
pub mod encode;
pub mod engine;
pub mod frame;
pub mod input;
pub mod kill;
pub mod latest;
pub mod metrics;
pub mod mock;
pub mod pacer;
pub mod protocol;
pub mod replay;
pub mod step;
pub mod synth;
pub mod tools;

#[cfg(test)]
mod testutil {
    pub use crate::synth::solid_frame;
}
