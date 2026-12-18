//! ATProtocol: XRPC, MST/repo/CAR (via `atrium-*`), PLC, OAuth, firehose.
//!
//! Records ingest through the faithful layer with an NSID-derived namespace, so
//! **any** lexicon round-trips without a mapping. Mapped lexicons additionally
//! assert canonical triples onto the shared subject.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod blob;
pub mod blob_index;
pub mod blocks;
pub mod books;
pub mod client_assertion;
pub mod client_metadata;
pub mod data_model;
pub mod firehose;
pub mod head;
pub mod identity;
pub mod ingest;
pub mod keys;
pub mod layout;
pub mod legacy;
pub mod lexicon;
pub mod oauth;
pub mod plc;
pub mod preferences;
pub mod profile;
pub mod profile_pending;
pub mod record;
pub mod record_body;
pub mod relocate;
pub mod repo;
pub mod resync;
pub mod service_auth;
pub mod state;
pub mod tid;
