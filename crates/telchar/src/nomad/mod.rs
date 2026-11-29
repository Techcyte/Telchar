//! Exposes Nomad execution and allocation-initiated callback transfer behavior.

pub mod authentication;
pub mod backend;
pub mod callback;
pub mod callback_http;
pub mod callback_service;
pub(crate) mod diagnostics;
pub mod protocol;

pub mod transfer_codec;
