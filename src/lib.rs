//! flowtap: drive Google Flow (flow.google.com) from Rust.
//!
//! * a Chromium-based browser (Brave) on flowtap's own profile holds the Google session and
//!   mints reCAPTCHA tokens; it runs headless unless a human must act;
//! * requests whose shape is known go out directly (batchexecute over reqwest, or the page's
//!   own `fetch`), the rest are learned once from Flow's UI (`capture`);
//! * every billable submit is written to a local SQLite ledger with an idempotency key
//!   before it is sent, capped per call and per day, one at a time by default.
//!
//! The library entry point is [`Flow`].

// Every fallible function returns the one crate error type, [`Error`], whose variants are
// documented in `error.rs` together with whether credits may have been spent and the next
// step; repeating that in an `# Errors` section on each function would add nothing.
#![allow(clippy::missing_errors_doc)]

pub mod browser;
pub mod capture;
pub mod cdp;
pub mod config;
pub mod cookies;
pub mod error;
pub mod flow;
pub mod image;
pub mod keystore;
pub mod ledger;
pub mod models;
pub mod mp4;
pub mod payloads;
pub mod redact;
pub mod session;
pub mod slots;
pub mod template;
pub mod ui;
pub mod wire;

pub use config::Config;
pub use error::{Charged, Error, NextAction, Result};
pub use flow::{
    Credits, Flow, GenRequest, JobResult, MediaItem, Plan, ProjectInfo, UpscaleRequest,
};
pub use image::{
    ImageAspect, ImageModel, ImagePlan, ImageRequest, ImageResult, ImageSize, Thinking,
};
pub use ledger::{Job, State};
pub use models::{Aspect, Mode, Model, Resolution, Scale};
