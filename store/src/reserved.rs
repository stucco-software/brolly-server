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
///
/// Two rules a guard can rely on, and two it must keep:
///
/// - the store asks only about resources under the storage root;
/// - an auxiliary (`.acl`, `.meta`) is never [`Class::Reserved`] or
///   [`Class::Collection`] to the store: either answer reads as
///   [`Class::Open`], so no guard can make one a record. A guard may answer
///   [`Class::Malformed`] for an auxiliary of no place in its space, and the
///   store then refuses `put` and `append` of it but allows `remove`, as for
///   any malformed position;
/// - every ancestor of an `Open` or `Collection` position must itself be
///   `Open` or `Collection`: `put` and `append` create missing intermediate
///   containers without asking the guard about them;
/// - no descendant of a `Collection` but an auxiliary is `Open` or
///   `Collection` (its members are records, and anything deeper is
///   malformed): a caller that finishes a new collection in the same write
///   relies on a collection being made only as the addressed target, never
///   on the way to another.
pub trait ReservedSpace: Send + Sync {
    /// Classify `resource`, an IRI under the storage root `root` (which ends
    /// in `/`).
    fn classify(&self, root: &str, resource: &str) -> Class;
}
