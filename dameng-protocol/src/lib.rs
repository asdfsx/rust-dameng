//! Dameng database wire protocol implementation.
//!
//! This crate implements the binary wire protocol used to communicate
//! with Dameng database servers, based on reverse-engineered protocol captures.

pub mod compress;
pub mod error;
pub mod frame;
pub mod message;
pub mod security;

pub use error::{Error, Result, ServerError};
pub use frame::Frame;
pub use message::response::{Column, Row, ExecResponse};
