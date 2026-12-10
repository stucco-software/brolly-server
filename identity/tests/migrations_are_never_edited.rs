//! A migration that has shipped is never edited.
//!
//! main deploys to production, and sqlx refuses to start against a database
//! whose applied migration no longer matches its file (`VersionMismatch`).
//! On 2026-12-10 an in-place edit of 20261209000001 kept id.stucco.software
//! down for two hours. So every migration's checksum is pinned in
//! `migrations/checksums.txt`: a change to an existing file fails here, and
//! a new migration must be added to the list (append a line; never change
//! one). To correct a shipped migration, write a new one.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_identity::db::MIGRATOR;
use std::collections::BTreeMap;

fn pinned() -> BTreeMap<i64, String> {
    let text = include_str!("../../migrations/checksums.txt");
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (version, sum) = line.split_once(' ').expect("`version checksum`");
            (version.parse().expect("a version"), sum.trim().to_string())
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn no_shipped_migration_has_changed_and_every_one_is_pinned() {
    let pinned = pinned();
    for migration in MIGRATOR.iter() {
        let sum = hex(&migration.checksum);
        match pinned.get(&migration.version) {
            Some(expected) => assert_eq!(
                &sum, expected,
                "migration {} ({}) changed after it shipped: write a new migration instead",
                migration.version, migration.description
            ),
            None => panic!(
                "migration {} ({}) is not pinned: append `{} {}` to migrations/checksums.txt",
                migration.version, migration.description, migration.version, sum
            ),
        }
    }
    let versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
    for version in pinned.keys() {
        assert!(
            versions.contains(version),
            "migration {version} is pinned but gone: shipped migrations are never deleted"
        );
    }
}
