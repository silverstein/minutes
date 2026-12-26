//! Windows system-audio capture through WASAPI loopback, with no virtual cable.
//!
//! WASAPI can record what an output device plays, and cpal does that when an
//! input stream is built on an output device. This module makes such a stream
//! behave like every other call source: an even flow of 16 kHz mono chunks.
//!
//! - `timeline` puts packets on the clock and fills idle time with silence.
//! - `recovery` decides when to open the stream again, and when it is lost.
//! - `lane` joins those two for one output device.
//! - `engine` mixes the default and the communications device into chunks.
//! - `worker` runs the engine on threads.
//! - `notices` tells the user what happened.
//! - `device` and `endpoints` are the only parts that talk to Windows.
//!
//! The other parts are also built for the tests on macOS and Linux, because CI
//! has no audio devices and most of what can go wrong is in them.

#[cfg(target_os = "windows")]
mod device;
#[cfg(target_os = "windows")]
mod endpoints;
mod engine;
mod lane;
#[cfg(target_os = "windows")]
mod notices;
mod recovery;
mod timeline;
mod worker;

#[cfg(target_os = "windows")]
pub(crate) use device::{followed_output_name, start};
#[cfg(test)]
pub(crate) use engine::{LoopbackEngine, LoopbackEvent};
#[cfg(test)]
pub(crate) use lane::{Role, StreamId};
#[cfg(test)]
pub(crate) use recovery::OpenError;
#[cfg(test)]
pub(crate) use timeline::LoopbackPacket;
#[cfg(target_os = "windows")]
pub(crate) use worker::{LoopbackCapture, MissingDevice};
