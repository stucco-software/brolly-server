//! Test fixtures and container provisioning.
//!
//! `cargo test` provisions its own Postgres through testcontainers, so a clean
//! clone needs no environment setup and **no test is `#[ignore]`d**. A test that
//! only runs when someone remembers to set an env var eventually stops passing
//! — the previous codebase had 228 such tests.
//!
//! Requires a running Docker daemon. That is the one prerequisite, and it is
//! checked loudly rather than skipped silently.

// This crate is dev-only. A fixture that cannot start should abort loudly with a
// useful message rather than thread `Result` through every test signature.
#![allow(clippy::expect_used)]

pub mod atproto;

/// Whether this run puts XRPC record writes through stage 4c's one sequence:
/// `BROLLY_TEST_ONE_WRITE_PATH=1`. Every test harness that builds an
/// `AppState` reads it, so the whole suite runs on either path; it never
/// skips a test. The switch production flips is
/// `record_write::ONE_WRITE_PATH` (stage 4c, Decision G); this only lets the
/// suite prove the flip safe before it happens.
pub fn one_write_path() -> bool {
    std::env::var("BROLLY_TEST_ONE_WRITE_PATH").is_ok_and(|value| value == "1")
}

/// Whether this run turns on one profile (stage 4c, part e):
/// `BROLLY_TEST_PROFILE_SYNC=1`. Every harness that builds an `AppState`
/// reads it, so the whole suite runs either way. The switch production
/// flips is `profile_sync::PROFILE_SYNC`.
pub fn profile_sync() -> bool {
    std::env::var("BROLLY_TEST_PROFILE_SYNC").is_ok_and(|value| value == "1")
}

/// Whether this run turns on media (stage 4d): `BROLLY_TEST_MEDIA_SYNC=1`.
/// The switch production flips is `media::MEDIA_SYNC`.
pub fn media_sync() -> bool {
    std::env::var("BROLLY_TEST_MEDIA_SYNC").is_ok_and(|value| value == "1")
}

/// Whether this run turns on Mastodon Tier 1 (spec 2026-12-17):
/// `BROLLY_TEST_MASTODON_TIER_1=1`. The switch production flips is
/// `social::MASTODON_TIER_1`.
pub fn mastodon_tier_1() -> bool {
    std::env::var("BROLLY_TEST_MASTODON_TIER_1").is_ok_and(|value| value == "1")
}

/// Whether this run turns on instance moderation (spec 2026-12-18):
/// `BROLLY_TEST_INSTANCE_MODERATION=1`. The switch production flips is
/// `moderation::INSTANCE_MODERATION`.
pub fn instance_moderation() -> bool {
    std::env::var("BROLLY_TEST_INSTANCE_MODERATION").is_ok_and(|value| value == "1")
}

/// Whether this run turns on Mastodon Tier 2 (spec 2026-12-18):
/// `BROLLY_TEST_MASTODON_TIER_2=1`, and only with Tier 1 on, as `main.rs`
/// sets it from `tier_2::MASTODON_TIER_2`.
pub fn mastodon_tier_2() -> bool {
    mastodon_tier_1()
        && std::env::var("BROLLY_TEST_MASTODON_TIER_2").is_ok_and(|value| value == "1")
}

/// Whether this run turns on Mastodon streaming (spec 2026-12-18):
/// `BROLLY_TEST_MASTODON_STREAMING=1`, and only with Tier 1 on.
pub fn mastodon_streaming() -> bool {
    mastodon_tier_1()
        && std::env::var("BROLLY_TEST_MASTODON_STREAMING").is_ok_and(|value| value == "1")
}

/// Whether this run turns on Mastodon Web Push (spec 2026-12-18):
/// `BROLLY_TEST_MASTODON_PUSH=1`, and only with Tier 1 on.
pub fn mastodon_push() -> bool {
    mastodon_tier_1() && std::env::var("BROLLY_TEST_MASTODON_PUSH").is_ok_and(|value| value == "1")
}

/// Whether this run turns on the Bluesky account items (spec 2026-12-18):
/// `BROLLY_TEST_BLUESKY_ACCOUNT=1`. Stands alone.
pub fn bluesky_account() -> bool {
    std::env::var("BROLLY_TEST_BLUESKY_ACCOUNT").is_ok_and(|value| value == "1")
}

use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use sqlx::{Connection, PgConnection, PgPool};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::ImageExt;
use testcontainers_modules::testcontainers::runners::AsyncRunner;

/// A throwaway database plus a connected pool.
///
/// Every test gets a database of its own, created fresh and empty, so tests
/// stay as isolated as they were when each had its own container. The
/// databases live in **one Postgres container per test binary**: starting a
/// container per test cost most of the suite's wall time and was the likely
/// source of the `PoolTimedOut` flakes (a pool racing a server still
/// booting).
pub struct TestDb {
    /// The connection URL — a second pool opened on it is the test stand-in
    /// for a second process (1, G).
    pub url: String,
    pub pool: PgPool,
}

/// The binary's one Postgres server.
struct Server {
    port: u16,
}

static SERVER: OnceLock<Server> = OnceLock::new();

/// Names each test database; unique within the binary, which is all a
/// per-binary container needs.
static NEXT_DB: AtomicU64 = AtomicU64::new(0);

/// Start the binary's Postgres, once.
///
/// Started on its own thread and runtime: each `#[tokio::test]` has its own
/// runtime, and the container must not belong to whichever test asked first.
/// Concurrent first callers wait on the `OnceLock`.
fn server() -> &'static Server {
    SERVER.get_or_init(|| {
        std::thread::spawn(start)
            .join()
            .expect("the thread starting postgres panicked")
    })
}

fn start() -> Server {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime to start postgres on");
    runtime.block_on(async {
        let container = Postgres::default()
            // The module's own `-c fsync=off`, and room for every test in
            // the binary running at once, each with its own pool.
            .with_cmd(["-c", "fsync=off", "-c", "max_connections=1000"])
            .start()
            .await
            .expect("start postgres container (is the Docker daemon running?)");
        let port = container
            .get_host_port_ipv4(5432)
            .await
            .expect("map postgres port");
        remove_when_this_process_exits(container.id());
        // The container outlives every test in the binary, and a static is
        // never dropped, so its `Drop` could not remove it anyway; the
        // reaper below does.
        std::mem::forget(container);
        Server { port }
    })
}

/// Remove the container (and its anonymous data volume) once this test
/// binary has exited — however it exits, a crash or a kill included.
///
/// A detached shell polls this process and runs `docker rm -f -v` when it is
/// gone. It needs `sh` and the `docker` CLI, with the same `DOCKER_HOST` the
/// tests use (it inherits the environment). If either is missing the
/// container is left behind, labelled by its image, `postgres:11-alpine`.
fn remove_when_this_process_exits(id: &str) {
    let script = format!(
        "while kill -0 {pid} 2>/dev/null; do sleep 1; done; docker rm -f -v {id} >/dev/null 2>&1",
        pid = std::process::id(),
    );
    // Best effort: a missing reaper leaks a container, not a test result.
    let _ = Command::new("sh")
        .args(["-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// A fresh, empty database on the binary's Postgres, and a pool on it.
///
/// Panics with an actionable message if Docker is unavailable — that is a
/// broken environment, not a reason to skip the test.
pub async fn postgres() -> TestDb {
    let port = server().port;
    let base = format!("postgres://postgres:postgres@127.0.0.1:{port}");
    let name = format!("test_{}", NEXT_DB.fetch_add(1, Ordering::Relaxed));

    let mut admin = PgConnection::connect(&format!("{base}/postgres"))
        .await
        .expect("connect to test postgres");
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut admin)
        .await
        .expect("create a test database");
    let _ = admin.close().await;

    let url = format!("{base}/{name}");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    TestDb { url, pool }
}
