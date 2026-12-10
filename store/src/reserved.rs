//! The reserved-space guard (stage 4c, H0).
//!
//! A protocol that keeps its own records in a pod (ATProto, under `/~/at/`)
//! reserves the places those records live. The store knows no protocol's
//! shape: a [`ReservedSpace`] installed on the
//! [`StoreManager`](crate::StoreManager) classifies each resource under a
//! pod's storage root, and [`PodWrite`](crate::PodWrite) enforces it:
//!
//! - `put` and `append` refuse [`Class::Reserved`] and [`Class::Malformed`];
//! - `remove` refuses [`Class::Reserved`] only, so a resource left at a
//!   malformed position (from before the guard) can still be deleted;
//! - `put_record` and `remove_record` write [`Class::Reserved`] positions and
//!   nothing else, and refuse with `StoreError::NoGuard` when no guard is
//!   installed.
//!
//! With no guard every resource is [`Class::Open`], and the store behaves as
//! it did before the guard existed.

/// Where a resource sits relative to a reserved space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Ordinary storage: whoever holds the mode writes it.
    Open,
    /// A container the protocol names (an ATProto collection): ordinary to
    /// create and delete; its direct members are `Reserved`.
    Collection,
    /// A record's position: written by the protocol only.
    Reserved,
    /// Inside the reserved space, but no place the protocol names.
    Malformed,
}

/// A protocol's reserved space, as the store enforces it.
pub trait ReservedSpace: Send + Sync {
    /// Classify `resource`, an IRI under the storage root `root` (which ends
    /// in `/`).
    fn classify(&self, root: &str, resource: &str) -> Class;
}
