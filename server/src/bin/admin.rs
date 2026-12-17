//! `brolly-admin` — the operational commands there was previously no way to run.
//!
//! Minting an invite meant hand-writing a SHA-256 into Postgres, and a deferred
//! PLC registration had a queue with nothing to drain it. Both are things an
//! operator needs on day one, and neither is worth a web surface.
//!
//! Printing is the entire point of a CLI, so the workspace's `print_stdout`
//! deny is lifted here and nowhere else. It exists because a *library* that
//! prints has no way to be quiet; a binary whose output is its product does not
//! have that problem.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

const USAGE: &str = "\
brolly-admin — operational commands

USAGE:
    brolly-admin invite [--uses N] [--expires-days N] [--admin]
    brolly-admin promote <username>
    brolly-admin demote <username>
    brolly-admin plc-retry [--dry-run]
    brolly-admin blob-sweep [--apply]
    brolly-admin atproto resync <username>|--all
    brolly-admin atproto relocate <username>|--all --force
    brolly-admin atproto blob-index <username>|--all
    brolly-admin media requeue <username>|--all
    brolly-admin whoami <username>
    brolly-admin quota <username> [<size>|default]
    brolly-admin agent-account <handle> [--email <address>]
    brolly-admin link-webid <handle> <webid>
    brolly-admin unlink-webid <handle> <webid>
    brolly-admin webids <handle>
    brolly-admin agent-credentials <webid>

COMMANDS:
    invite       Mint an invite code and print it. The code is shown once;
                 only its hash is stored. --admin makes the account it
                 creates an admin, which is how an instance is handed over
                 without also handing over the database password.
    promote      Make a member an admin.
    demote       Make an admin an ordinary member. Refuses the last one.
    plc-retry    Submit PLC operations the directory has not accepted yet.
                 Safe to re-run — already-submitted operations are skipped.
    blob-sweep   Report every pod blob no resource record names, and remove
                 it with --apply (ADR 0013's promised orphan sweep; spec 4,
                 H7). Read-only without it. Runs with the server STOPPED:
                 a running server holds the stores' locks.
    atproto resync
                 Move a member's records to /~/at/{collection}/{rkey} if
                 their pod is still in the old layout, or else rebuild
                 them there from their ATProto repo, repairing a logged
                 pod-write failure; touches nothing a record write did not
                 make. --all does every active member with a repo. Runs
                 with the server STOPPED. A taken-down member is refused
                 (the server's recovery pass relocates them). A record
                 left in place, by a move or a rebuild, is counted and
                 named: kept when its place holds something else, skipped
                 when it has no place under /~/at/. A rebuild marks the
                 member dirty first. One that fails part way and drops an
                 older pod head leaves them dirty, and the server's
                 recovery pass finishes it; one that keeps the pod head
                 (already at the head rebuilt to) needs the failures fixed
                 and another resync.
    atproto relocate
                 Run the move to /~/at/ again on a pod already marked as
                 moved: the repair for a pod marked wrongly (records still
                 at the old /~/{collection}/{rkey}), and the way to place a
                 record the move skipped because its place under /~/at/
                 held something else, once that place has been cleared
                 (Solid DELETEs reach record places only once Solid writes
                 to records land; until then nothing in brolly clears one).
                 Requires --force. Runs with the server STOPPED; taken-down
                 members too. --all does every member with a repo, one at
                 a time, reporting each and carrying on past a failure;
                 it exits non-zero if any failed. A pod with no storage
                 root (or another's) is skipped with a warning. It is the repair after
                 a rollback (docs/deploying.md, Rollout 3).
    atproto blob-index
                 Rebuild a member's record-to-blob index (stage 4d, P7) at
                 their current head, stamping it exact, and queue any blob
                 it no longer names for the media cleanup. --all does
                 every active member. A dirty member is refused: the
                 server's recovery pass repairs them first. Runs with the
                 server STOPPED.
    media requeue
                 Queue every marked upload in a member's /~/media/ for the
                 media cleanup (stage 4d, P9), due now: rebuilds the queue
                 from the marks in the pod. The cleanup still keeps
                 anything referenced, linked or less than a day old, and a
                 requeue never brings a logged legacy deletion forward.
                 --all does every active member. Runs with the server
                 STOPPED.
    whoami       Print what a member's identity resolves to.
    quota        Print a member's quota, or set it: a size like 5G, 512M
                 or 1.5G (binary units; plain digits are bytes), or the
                 word default to clear the override. The instance default
                 is BROLLY_POD_QUOTA_BYTES, read here as the server reads it.
    agent-account
                 Create a service account — the same substance every
                 signup gets (row, pod, ATProtocol identity), through the
                 same door the CLI is: no invite, and the reserved list the
                 front end enforces does not apply, though the instance's
                 own (admin, www, ...) still does. The password is generated
                 and printed to stdout once; only its hash is stored.
                 Step 1 of the agent path. The admin console's Agents page
                 runs the same steps in-process, server up (ADR 0021) —
                 these commands are the scriptable path.
    link-webid   Link a WebID to an account (ADR 0020): the WebID's own
                 document must name this issuer in solid:oidcIssuer — it is
                 dereferenced from the live WebID, so a stale local copy
                 proves nothing. Step 2 of the agent path. Re-running against
                 the same account is a no-op; a WebID linked to another
                 account is refused.
    unlink-webid Remove a WebID's link — and with it every credential minted
                 for it. The kill switch for a compromised agent WebID.
    webids       List the WebIDs linked to an account.
    agent-credentials
                 Mint a client_credentials id/secret pair for a linked
                 WebID (ADR 0020) and print both to stdout, the id on the
                 first line and the secret on the second. This is the only
                 time the secret is shown; only its hash is stored. Step 3
                 of the agent path. A pair stays valid until the WebID is
                 unlinked; minting does not retire earlier pairs.

ENVIRONMENT:
    DATABASE_URL            required
    BROLLY_BASE_DOMAIN      defaults to brolly.test
    BROLLY_DATA_DIR         blob-sweep, atproto resync and agent-account;
                            defaults to data, as the server does.
                            agent-account opens the
                            stores the way the server does — run it with the
                            server STOPPED on a single-host deployment, or
                            use the console's Agents page instead, which
                            runs the same path in-process with the server
                            up.
    BROLLY_POD_QUOTA_BYTES  quota only; the instance default, as the server reads it
";

#[tokio::main]
async fn main() -> ExitCode {
    // `plc-retry` builds a reqwest client, and with `rustls-no-provider` that
    // panics until a provider is installed. First, so no command can get ahead of it.
    brolly_server::tls::install_crypto_provider();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };

    // Help before the database. Connecting first meant `--help` failed with a
    // pool timeout on a machine with no database running, which is exactly the
    // machine most likely to be asking for help.
    if matches!(command, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    let database_url = match std::env::var("DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            eprintln!("DATABASE_URL is not set");
            return ExitCode::FAILURE;
        }
    };
    let pool = match sqlx::PgPool::connect(&database_url).await {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!("could not connect to the database: {e}");
            eprintln!("DATABASE_URL={database_url}");
            eprintln!("is the stack up? `docker compose up -d postgres`");
            return ExitCode::FAILURE;
        }
    };

    let base_domain =
        std::env::var("BROLLY_BASE_DOMAIN").unwrap_or_else(|_| "brolly.test".to_string());

    match command {
        "invite" => invite(&pool, &args).await,
        "promote" => set_role(&pool, &args, "admin").await,
        "demote" => set_role(&pool, &args, "member").await,
        "plc-retry" => plc_retry(&pool, &args).await,
        "blob-sweep" => blob_sweep(&pool, &args).await,
        "atproto" => atproto(&pool, &base_domain, &args).await,
        "media" => media(&pool, &base_domain, &args).await,
        "whoami" => whoami(&pool, &base_domain, &args).await,
        "quota" => quota(&pool, &args).await,
        "agent-account" => agent_account(&pool, &base_domain, &args).await,
        "link-webid" => link_webid(&pool, &base_domain, &args).await,
        "unlink-webid" => unlink_webid(&pool, &args).await,
        "webids" => webids(&pool, &args).await,
        "agent-credentials" => agent_credentials(&pool, &args).await,
        other => {
            eprintln!("unknown command: {other}\n\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}

/// Read `--flag value` out of the argument list.
fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

async fn invite(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let uses: i32 = match flag(args, "--uses").as_deref().map(str::parse) {
        Some(Ok(n)) if n > 0 => n,
        Some(_) => {
            eprintln!("--uses must be a positive integer");
            return ExitCode::FAILURE;
        }
        None => 1,
    };
    let expires = match flag(args, "--expires-days")
        .as_deref()
        .map(str::parse::<i64>)
    {
        Some(Ok(days)) if days > 0 => Some(time::Duration::days(days)),
        Some(_) => {
            eprintln!("--expires-days must be a positive integer");
            return ExitCode::FAILURE;
        }
        None => None,
    };

    let admin = args.iter().any(|a| a == "--admin");
    // An admin invite with several uses is a mistake rather than an intent:
    // the whole point of it is that it is spent. Refusing is cheaper than
    // discovering three admins nobody meant to create.
    if admin && uses != 1 {
        eprintln!("--admin invites are single-use; drop --uses");
        return ExitCode::FAILURE;
    }
    let grants = admin.then_some("admin");

    match brolly_identity::db::create_invite(pool, None, uses, expires, grants).await {
        Ok(code) => {
            // The code itself, alone on stdout, so it can be piped. Everything
            // else goes to stderr — a caller doing `CODE=$(brolly-admin invite)`
            // should get the code and not a paragraph.
            println!("{code}");
            eprintln!(
                "invite created: {uses} use(s){}{}",
                expires
                    .map(|d| format!(", expires in {} days", d.whole_days()))
                    .unwrap_or_default(),
                if admin { ", grants ADMIN" } else { "" }
            );
            eprintln!("this is the only time it is shown; only its hash is stored");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("could not create an invite: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `promote` and `demote` are the same operation with a different target role.
///
/// Demoting the last admin is refused rather than warned about: an instance
/// with no admin cannot be recovered from the web at all, and the operator
/// running this may not be the person who discovers that.
async fn set_role(pool: &sqlx::PgPool, args: &[String], role: &str) -> ExitCode {
    let Some(username) = args.get(1) else {
        eprintln!(
            "usage: brolly-admin {} <username>",
            if role == "admin" { "promote" } else { "demote" }
        );
        return ExitCode::FAILURE;
    };

    let user = match brolly_identity::db::find_by_username(pool, username).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            eprintln!("no such member: {username}");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("lookup failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    if user.role == role {
        eprintln!("{username} is already {role}");
        return ExitCode::SUCCESS;
    }

    if role == "member" && user.is_admin() {
        match brolly_identity::db::count_admins(pool).await {
            Ok(1) => {
                eprintln!("{username} is the only active admin; promote someone else first");
                return ExitCode::FAILURE;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("could not count admins: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    match brolly_identity::db::set_role(pool, user.id, role).await {
        Ok(()) => {
            println!("{username}\t{role}");
            // Sessions resolve the user per request, so this is live for
            // anyone already signed in — no re-login, and no stale grant.
            eprintln!("{username} is now {role}; existing sessions see it immediately");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("could not set the role: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `quota <username>` prints; `quota <username> <size>` sets; `quota
/// <username> default` clears. The CLI is the database, not a person, so
/// the setter is recorded as nobody. The instance default is read as the
/// server reads it, so the readback names the number the writes use.
async fn quota(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let Some(username) = args.get(1) else {
        eprintln!("usage: brolly-admin quota <username> [<size>|default]");
        return ExitCode::FAILURE;
    };
    // An unquoted `512 MiB` arrives as two arguments; reading only the first
    // would set 512 bytes and succeed. Refuse rather than misread.
    if args.len() > 3 {
        eprintln!(
            "usage: brolly-admin quota <username> [<size>|default] — quote a size with a space: \"512 MiB\""
        );
        return ExitCode::FAILURE;
    }
    let user = match brolly_identity::db::find_by_username(pool, username).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            eprintln!("no such member: {username}");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("lookup failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    enum Change {
        Print,
        Clear,
        Set(i64),
    }
    let change = match args.get(2).map(String::as_str) {
        None => Change::Print,
        Some(word) if word.eq_ignore_ascii_case("default") => Change::Clear,
        Some(size) => match brolly_domain::media::parse_size(size) {
            // `parse_size` caps at `i64::MAX`, so the fallback cannot fire.
            Ok(bytes) => Change::Set(i64::try_from(bytes).unwrap_or(i64::MAX)),
            Err(e) => {
                eprintln!("{size}: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let written = match change {
        Change::Print => Ok(false),
        Change::Clear => brolly_identity::db::set_quota(pool, user.id, None, None)
            .await
            .map(|()| true),
        Change::Set(bytes) => brolly_identity::db::set_quota(pool, user.id, Some(bytes), None)
            .await
            .map(|()| true),
    };
    let written = match written {
        Ok(written) => written,
        Err(e) => {
            eprintln!("could not set the quota: {e}");
            return ExitCode::FAILURE;
        }
    };
    let readback_failed = if written {
        "quota set; readback failed"
    } else {
        "readback failed"
    };

    // Read back rather than echo: what is printed is what is stored.
    let instance_default = std::env::var("BROLLY_POD_QUOTA_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(brolly_domain::media::DEFAULT_POD_QUOTA_BYTES);
    let (user, provenance) = match (
        brolly_identity::db::find_by_id(pool, user.id).await,
        brolly_identity::db::quota_provenance(pool, user.id).await,
    ) {
        (Ok(Some(user)), Ok(provenance)) => (user, provenance),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("{readback_failed}: {e}");
            return ExitCode::FAILURE;
        }
        (Ok(None), _) => {
            eprintln!("{readback_failed}: no such member: {username}");
            return ExitCode::FAILURE;
        }
    };
    let origin = match provenance {
        Some(p) => format!("set {}", p.set_at.date()),
        None => "instance default".to_string(),
    };
    println!(
        "@{username}: {} ({origin})",
        brolly_domain::media::format_size(user.quota(instance_default))
    );
    ExitCode::SUCCESS
}

async fn plc_retry(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let dry_run = args.iter().any(|a| a == "--dry-run");

    let pending = match brolly_atproto::identity::unsubmitted(pool).await {
        Ok(pending) => pending,
        Err(e) => {
            eprintln!("could not read the operation log: {e}");
            return ExitCode::FAILURE;
        }
    };

    if pending.is_empty() {
        eprintln!("nothing pending; every operation has been accepted");
        return ExitCode::SUCCESS;
    }
    eprintln!("{} operation(s) awaiting the directory", pending.len());

    if dry_run {
        for entry in &pending {
            println!("{}\t{}", entry.did, entry.cid);
        }
        return ExitCode::SUCCESS;
    }

    // Not `Client::new()`: on a host with no CA bundle, building panics there.
    // Say what's wrong and exit non-zero instead.
    let client = match brolly_server::tls::https_client() {
        Ok(client) => client,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let mut failed = 0usize;
    for entry in &pending {
        match brolly_atproto::plc::submit(&client, &entry.did, &entry.operation).await {
            Ok(()) => {
                if let Err(e) = brolly_atproto::identity::mark_submitted(pool, &entry.cid).await {
                    eprintln!("{}: submitted but not recorded: {e}", entry.did);
                    failed += 1;
                } else {
                    println!("{}\tsubmitted", entry.did);
                }
            }
            Err(e) => {
                // Retryable and rejected are different problems: one means wait,
                // the other means look. Saying which saves an operator the guess.
                eprintln!(
                    "{}: {e} ({})",
                    entry.did,
                    if e.is_retryable() {
                        "retryable"
                    } else {
                        "will not succeed unchanged"
                    }
                );
                failed += 1;
            }
        }
    }

    if failed > 0 {
        eprintln!("{failed} of {} failed", pending.len());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// ADR 0013's promised orphan sweep, delivered as an operator verb (spec 4,
/// H7): for every member, the pod's `blobs/` directory walked against every
/// digest the metadata graph names. Unreferenced bytes are reported; with
/// `--apply` they are removed.
///
/// Read-only by default, because the diff can be wrong in exactly one way
/// that matters — run against a live server it would report blobs the server
/// is a commit away from referencing — and it cannot even open the stores
/// then: RocksDB lets one process open a directory once, so a running server
/// makes this fail on the instance store before a single pod is reached. Run
/// it with the server stopped.
///
/// `blobs/` only, never the pod directory as a whole: the pod also holds
/// `repo/`, the ATProto repo's CAR blocks, referenced by repo history and not
/// by the resource metadata graph — a whole-pod diff would delete every repo
/// block.
async fn blob_sweep(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let apply = args.iter().any(|a| a == "--apply");
    let data_dir = std::env::var("BROLLY_DATA_DIR").unwrap_or_else(|_| "data".to_string());

    let users = match brolly_identity::db::list_users(pool).await {
        Ok(users) => users,
        Err(e) => {
            eprintln!("could not list members: {e}");
            return ExitCode::FAILURE;
        }
    };

    // The server's own budget numbers: the walk holds one pod at a time, and
    // the LRU keeps a handful open rather than all of them.
    let stores = match brolly_server::open_stores(&data_dir, 4, 60) {
        Ok(stores) => stores,
        Err(e) => {
            eprintln!("could not open the stores under {data_dir}: {e}");
            eprintln!("is the server running? it holds the stores' locks; stop it first");
            return ExitCode::FAILURE;
        }
    };

    let mut failed = 0usize;
    let mut found = 0usize;
    let mut bytes = 0u64;
    for user in users {
        // No pod directory, nothing to sweep — and opening would create one,
        // which a read-only report has no business doing.
        if !stores.pod_exists(user.id) {
            continue;
        }
        // One pod at a time: open it, read the digests its records name, walk
        // `blobs/` against them. A pod that fails to open or read is reported
        // and skipped — the other pods' reports are still worth having.
        let orphans = match (|| {
            let pod = stores.pod(user.id)?;
            let referenced = pod.referenced_blob_digests()?;
            stores.blobs(user.id)?.orphans(&referenced)
        })() {
            Ok(orphans) => orphans,
            Err(e) => {
                eprintln!("{}: could not sweep the pod: {e}", user.username);
                failed += 1;
                continue;
            }
        };
        for orphan in orphans {
            if apply {
                match stores.blobs(user.id).and_then(|b| b.remove(&orphan.digest)) {
                    Ok(()) => println!(
                        "{}\t{}\t{}\tremoved",
                        user.username, orphan.digest, orphan.bytes
                    ),
                    Err(e) => {
                        eprintln!(
                            "{}: {} could not be removed: {e}",
                            user.username, orphan.digest
                        );
                        failed += 1;
                        continue;
                    }
                }
            } else {
                println!("{}\t{}\t{}", user.username, orphan.digest, orphan.bytes);
            }
            found += 1;
            bytes += orphan.bytes;
        }
    }

    eprintln!(
        "{found} orphaned blob(s), {bytes} byte(s){}",
        if apply {
            ", removed"
        } else {
            "; re-run with --apply to remove"
        }
    );
    if failed > 0 {
        eprintln!("{failed} pod(s) could not be swept");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// One member's report line: written, unchanged, removed, and what a
/// relocation left in place, if anything, with up to `relocate::NAMED` of
/// those named on stderr (stage 4c, H10).
fn print_report(username: &str, report: &brolly_atproto::resync::Report) {
    let mut line = format!(
        "{username}\t{} written\t{} unchanged\t{} removed",
        report.written, report.unchanged, report.removed
    );
    if report.kept > 0 || report.skipped > 0 {
        line.push_str(&format!(
            "\t{} kept\t{} skipped",
            report.kept, report.skipped
        ));
    }
    println!("{line}");
    for resource in &report.named {
        eprintln!("{username}: left in place: {resource}");
    }
}

/// `atproto resync <username>|--all` (stage 4b, H7; a relocation for an
/// unrelocated pod, stage 4c, H10) and `atproto relocate <username>
/// --force`.
async fn atproto(pool: &sqlx::PgPool, base_domain: &str, args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: brolly-admin atproto resync <username>|--all\n       \
                         brolly-admin atproto relocate <username>|--all --force\n       \
                         brolly-admin atproto blob-index <username>|--all";
    if args.get(1).map(String::as_str) == Some("relocate") {
        return relocate_again(pool, base_domain, args).await;
    }
    if args.get(1).map(String::as_str) == Some("blob-index") {
        return blob_index(pool, args).await;
    }
    let (Some("resync"), Some(target)) = (args.get(1).map(String::as_str), args.get(2)) else {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    };
    let all = target == "--all";
    let usernames: Vec<String> = if all {
        match brolly_identity::db::list_users(pool).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| row.status == "active")
                .map(|row| row.username)
                .collect(),
            Err(e) => {
                eprintln!("could not list members: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        vec![target.clone()]
    };

    let data_dir = std::env::var("BROLLY_DATA_DIR").unwrap_or_else(|_| "data".to_string());
    let stores = match brolly_server::open_stores(&data_dir, 4, 60) {
        Ok(stores) => stores,
        Err(e) => {
            eprintln!("could not open the stores under {data_dir}: {e}");
            eprintln!("is the server running? it holds the stores' locks; stop it first");
            return ExitCode::FAILURE;
        }
    };

    let mut failed = 0usize;
    for username in usernames {
        let user = match member(pool, &username).await {
            Ok(user) => user,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        // --all skips a member with no pod rather than creating one.
        if all && !stores.pod_exists(user.id) {
            continue;
        }
        match brolly_atproto::resync::resync(pool, &stores, &user, base_domain).await {
            Ok(report) => {
                print_report(&username, &report);
                for (resource, error) in &report.failed {
                    eprintln!("{username}: {resource}: {error}");
                    failed += 1;
                }
                if report.headless {
                    eprintln!(
                        "{username}: left dirty; the recovery pass will finish it once the server runs"
                    );
                } else if !report.failed.is_empty() {
                    // The head was at the rebuild's own: the pass finds the
                    // pod level and clears the row without rebuilding.
                    eprintln!(
                        "{username}: the pod head was kept; fix the failures above and resync again"
                    );
                }
            }
            Err(brolly_atproto::resync::ResyncError::NoRepo(_)) if all => {}
            Err(e) => {
                eprintln!("{username}: {e}");
                // Only a rebuild that failed after its dirty mark: anything
                // earlier touched neither the pod nor the books. Almost
                // always before reconciling (the repo couldn't be read), so
                // no head was dropped. A pod task that didn't finish is the
                // exception; its dirty row stays, so the pass still judges.
                if matches!(e, brolly_atproto::resync::ResyncError::Rebuild(_)) {
                    eprintln!(
                        "{username}: the pod head was kept; fix the failures above and resync again"
                    );
                }
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!("{failed} failure(s)");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// The members a `<username>|--all` argument names: `--all` is every
/// active member.
async fn targets(pool: &sqlx::PgPool, target: &str) -> Result<(bool, Vec<String>), ExitCode> {
    if target != "--all" {
        return Ok((false, vec![target.to_string()]));
    }
    match brolly_identity::db::list_users(pool).await {
        Ok(rows) => Ok((
            true,
            rows.into_iter()
                .filter(|row| row.status == "active")
                .map(|row| row.username)
                .collect(),
        )),
        Err(e) => {
            eprintln!("could not list members: {e}");
            Err(ExitCode::FAILURE)
        }
    }
}

/// The stores, opened as the server opens them; refused while it runs.
fn admin_stores() -> Result<brolly_store::StoreManager, ExitCode> {
    let data_dir = std::env::var("BROLLY_DATA_DIR").unwrap_or_else(|_| "data".to_string());
    brolly_server::open_stores(&data_dir, 4, 60).map_err(|e| {
        eprintln!("could not open the stores under {data_dir}: {e}");
        eprintln!("is the server running? it holds the stores' locks; stop it first");
        ExitCode::FAILURE
    })
}

/// `atproto blob-index <username>|--all` (stage 4d, P7): rebuild each
/// member's record-to-blob index at their current head. No member lock:
/// the server is stopped, as for `resync`.
async fn blob_index(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let Some(target) = args.get(2) else {
        eprintln!("usage: brolly-admin atproto blob-index <username>|--all");
        return ExitCode::FAILURE;
    };
    let (all, usernames) = match targets(pool, target).await {
        Ok(found) => found,
        Err(code) => return code,
    };
    let stores = match admin_stores() {
        Ok(stores) => stores,
        Err(code) => return code,
    };
    let mut failed = 0usize;
    for username in usernames {
        let Ok(user) = member(pool, &username).await else {
            failed += 1;
            continue;
        };
        if all && !stores.pod_exists(user.id) {
            continue;
        }
        match brolly_atproto::books::is_dirty(pool, user.id).await {
            Ok(false) => {}
            Ok(true) => {
                eprintln!(
                    "{username}: dirty; start the server so its recovery pass repairs them first"
                );
                failed += 1;
                continue;
            }
            Err(e) => {
                eprintln!("{username}: the dirty row did not read: {e}");
                failed += 1;
                continue;
            }
        }
        match brolly_server::media::rebuild_index(pool, &stores, user.id).await {
            Ok(brolly_server::media::Rebuilt::NoRepo) => {
                println!("{username}: no repo; nothing to index");
            }
            Ok(brolly_server::media::Rebuilt::Rebuilt { rows, dereferenced }) => {
                println!("indexed {username}: {rows} rows, {dereferenced} dereferenced");
            }
            Err(e) => {
                eprintln!("{username}: {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!("{failed} failure(s)");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// `media requeue <username>|--all` (stage 4d, P9): queue each member's
/// marked uploads, due now. No member lock: the server is stopped.
async fn media(pool: &sqlx::PgPool, base_domain: &str, args: &[String]) -> ExitCode {
    let (Some("requeue"), Some(target)) = (args.get(1).map(String::as_str), args.get(2)) else {
        eprintln!("usage: brolly-admin media requeue <username>|--all");
        return ExitCode::FAILURE;
    };
    let (all, usernames) = match targets(pool, target).await {
        Ok(found) => found,
        Err(code) => return code,
    };
    let stores = match admin_stores() {
        Ok(stores) => stores,
        Err(code) => return code,
    };
    let mut failed = 0usize;
    for username in usernames {
        let Ok(user) = member(pool, &username).await else {
            failed += 1;
            continue;
        };
        if all && !stores.pod_exists(user.id) {
            continue;
        }
        match brolly_server::media::requeue(pool, &stores, &user, base_domain).await {
            Ok(queued) => println!("requeued {username}: {queued} upload(s)"),
            Err(e) => {
                eprintln!("{username}: {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        eprintln!("{failed} failure(s)");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// `atproto relocate <username>|--all --force` (stage 4c, H10):
/// relocation's steps 1–3 again on a pod already marked, then the mark and
/// the pod head at the current head. Refused without `--force`: an
/// unrelocated pod is `atproto resync`'s to move, and a relocated one needs
/// this only when it was marked wrongly, a skipped record's place has been
/// cleared, or a reverted deployment wrote records at the old paths.
/// `--all` takes every member with a repo, whatever their status, one at a
/// time, and carries on past a failure.
async fn relocate_again(pool: &sqlx::PgPool, base_domain: &str, args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: brolly-admin atproto relocate <username>|--all --force";
    let (Some(target), Some("--force"), None) = (
        args.get(2)
            .filter(|a| !a.starts_with('-') || a.as_str() == "--all"),
        args.get(3).map(String::as_str),
        args.get(4),
    ) else {
        eprintln!("{USAGE}");
        eprintln!(
            "relocate runs the move to /~/at/ again on a pod already marked as moved; \
             --force says that is meant. To move a pod that hasn't been, use atproto resync."
        );
        return ExitCode::FAILURE;
    };
    let all = target == "--all";
    let usernames: Vec<String> = if all {
        match brolly_identity::db::list_users(pool).await {
            Ok(rows) => rows.into_iter().map(|row| row.username).collect(),
            Err(e) => {
                eprintln!("could not list members: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        vec![target.clone()]
    };
    let data_dir = std::env::var("BROLLY_DATA_DIR").unwrap_or_else(|_| "data".to_string());
    let stores = match brolly_server::open_stores(&data_dir, 4, 60) {
        Ok(stores) => stores,
        Err(e) => {
            eprintln!("could not open the stores under {data_dir}: {e}");
            eprintln!("is the server running? it holds the stores' locks; stop it first");
            return ExitCode::FAILURE;
        }
    };
    // Recorded if no server start has (a value already there is kept).
    let cutover =
        match brolly_atproto::layout::cutover(pool, brolly_atproto::layout::now_ms()).await {
            Ok(cutover) => cutover,
            Err(e) => {
                eprintln!("could not record the cutover: {e}");
                return ExitCode::FAILURE;
            }
        };
    let mut failed = 0usize;
    for username in usernames {
        let user = match member(pool, &username).await {
            Ok(user) => user,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        // --all skips a member with no pod rather than creating one.
        if all && !stores.pod_exists(user.id) {
            continue;
        }
        // No member lock: the server is stopped, so nothing else writes the
        // pod.
        match brolly_atproto::relocate::run_again(pool, &stores, &user, base_domain, cutover).await
        {
            Ok(moved) => print_report(&username, &moved.report()),
            Err(brolly_atproto::relocate::RelocateError::NoRepo(_)) if all => {}
            // Nothing to relocate, as a write's relocation finds it: a
            // warning, not a failure.
            Err(
                e @ (brolly_atproto::relocate::RelocateError::Store(
                    brolly_store::StoreError::NoRoot,
                )
                | brolly_atproto::relocate::RelocateError::NotThePodsRoot { .. }),
            ) if all => eprintln!("{username}: skipped, nothing to relocate: {e}"),
            Err(e) => {
                eprintln!("{username}: {e}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        if all {
            eprintln!("{failed} failure(s)");
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn whoami(pool: &sqlx::PgPool, base_domain: &str, args: &[String]) -> ExitCode {
    let Some(username) = args.get(1) else {
        eprintln!("usage: brolly-admin whoami <username>");
        return ExitCode::FAILURE;
    };

    let user = match brolly_identity::db::find_by_username(pool, username).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            eprintln!("no such member: {username}");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("lookup failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    println!("username   {}", user.username);
    println!("id         {}", user.id);
    println!("status     {}", user.status);
    println!("role       {}", user.role);
    println!(
        "webid      {}",
        brolly_identity::webid::webid(&user.username, base_domain)
    );
    println!(
        "actor      {}",
        brolly_identity::webid::actor(&user.username, base_domain)
    );
    println!(
        "did        {}",
        user.did_plc
            .as_deref()
            .unwrap_or("(none — not provisioned)")
    );

    match brolly_atproto::state::load(pool, user.id).await {
        Ok(Some(state)) => println!("repo       {} (rev {})", state.root_cid, state.rev.as_str()),
        Ok(None) => println!("repo       (none)"),
        Err(e) => eprintln!("repo       lookup failed: {e}"),
    }

    // Whether the wider network can actually resolve them, which is the
    // question `whoami` is usually being asked to answer.
    match brolly_atproto::identity::head(pool, user.id).await {
        Ok(Some(head)) => println!(
            "plc        {}",
            if head.submitted {
                "registered"
            } else {
                "pending — run `brolly-admin plc-retry`"
            }
        ),
        Ok(None) => println!("plc        (no operations)"),
        Err(e) => eprintln!("plc        lookup failed: {e}"),
    }

    ExitCode::SUCCESS
}

// --- the agent path (ADR 0020) ----------------------------------------------
//
// Three commands, in the order the operator runs them: the account, the
// link, the credentials. Each is separately re-runnable where that is safe
// (the account is not — a handle is somebody's the moment it exists), so a
// half-finished provisioning is finished by running the remaining steps,
// not by starting over.

/// A member looked up by handle, or the exit code for not finding one.
async fn member(pool: &sqlx::PgPool, handle: &str) -> Result<brolly_identity::db::User, ExitCode> {
    match brolly_identity::db::find_by_username(pool, handle).await {
        Ok(Some(user)) => Ok(user),
        Ok(None) => {
            eprintln!("no such member: {handle}");
            Err(ExitCode::FAILURE)
        }
        Err(e) => {
            eprintln!("lookup failed: {e}");
            Err(ExitCode::FAILURE)
        }
    }
}

/// `agent-account <handle> [--email <address>]` — the account an agent's
/// WebID links to. The password is generated, never chosen: it exists so
/// the row is a real account (a pod, a quota, an identity), and it is
/// printed once, to stdout, for the operator to pipe somewhere and lose.
async fn agent_account(pool: &sqlx::PgPool, base_domain: &str, args: &[String]) -> ExitCode {
    let Some(handle) = args.get(1).filter(|h| !h.starts_with('-')) else {
        eprintln!("usage: brolly-admin agent-account <handle> [--email <address>]");
        return ExitCode::FAILURE;
    };
    if let Err(reason) = brolly_server::auth::validate_username(handle) {
        eprintln!("{handle}: {reason}");
        return ExitCode::FAILURE;
    }
    let email = flag(args, "--email");
    let expected = if email.is_some() { 4 } else { 2 };
    if email.as_deref().is_some_and(str::is_empty) || args.len() != expected {
        eprintln!("usage: brolly-admin agent-account <handle> [--email <address>]");
        return ExitCode::FAILURE;
    }

    let data_dir = std::env::var("BROLLY_DATA_DIR").unwrap_or_else(|_| "data".to_string());
    let stores = match brolly_server::open_stores(&data_dir, 4, 60) {
        Ok(stores) => stores,
        Err(e) => {
            eprintln!("could not open the stores under {data_dir}: {e}");
            eprintln!("is the server running? it holds the stores' locks; stop it first");
            return ExitCode::FAILURE;
        }
    };

    // 32 bytes of entropy, hex: a password nobody types and nothing
    // remembers, which is the right kind for an account no human signs in
    // to. Printed to stdout alone, so it can be piped; everything else
    // goes to stderr.
    let password = brolly_identity::db::generate_secret();
    match brolly_server::provision::account(
        pool,
        &stores,
        handle,
        email.as_deref(),
        &password,
        brolly_server::admin::MEMBER,
        base_domain,
        None,
        // The server's switch, as `main.rs` reads it: with media on, the
        // new member's blob index is stamped at genesis (P7).
        brolly_server::media::MEDIA_SYNC,
    )
    .await
    {
        Ok((user, _)) => {
            println!("{password}");
            eprintln!(
                "account created: {handle}{} — a pod, an ATProtocol identity, and this \
                 generated password",
                email
                    .as_deref()
                    .map(|e| format!(" <{e}>"))
                    .unwrap_or_default()
            );
            eprintln!("this is the only time the password is shown; only its hash is stored");
            eprintln!(
                "webid      {}",
                brolly_identity::webid::webid(&user.username, base_domain)
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("could not create the account: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `link-webid <handle> <webid>` — the WebID's own document must name this
/// issuer, dereferenced live.
async fn link_webid(pool: &sqlx::PgPool, base_domain: &str, args: &[String]) -> ExitCode {
    let (Some(handle), Some(webid)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: brolly-admin link-webid <handle> <webid>");
        return ExitCode::FAILURE;
    };
    let Ok(user) = member(pool, handle).await else {
        return ExitCode::FAILURE;
    };

    // The server's own WebID fetcher: HTTPS from public addresses, cached
    // per WebID — the same transport the server verifies foreign tokens
    // with, widened by the same development switch when it is set
    // (ADR 0023), so the CLI and the server agree on what is linkable.
    let local_webids = brolly_server::client_metadata::local_webids_from_env();
    if local_webids {
        eprintln!(
            "warning: {} is set — development only, never in production: the WebID may be \
             fetched over plain http and from loopback and private addresses",
            brolly_server::client_metadata::LOCAL_WEBIDS_VAR
        );
    }
    let lookup = match brolly_server::client_metadata::webid_fetcher(local_webids) {
        Ok(fetcher) => fetcher,
        Err(e) => {
            eprintln!("could not build the fetcher: {e}");
            return ExitCode::FAILURE;
        }
    };
    match brolly_server::solid_oidc::link_webid(&lookup, pool, base_domain, &user, webid).await {
        Ok(brolly_solid::oidc::store::Linked::Now) => {
            println!("{handle}\t{webid}");
            eprintln!("linked; run `agent-credentials {webid}` to mint a pair");
            ExitCode::SUCCESS
        }
        Ok(brolly_solid::oidc::store::Linked::Already) => {
            println!("{handle}\t{webid}");
            eprintln!("already linked to {handle}; nothing to do");
            ExitCode::SUCCESS
        }
        Ok(brolly_solid::oidc::store::Linked::AnotherAccount) => {
            eprintln!("{webid} is linked to another account; unlink it there first");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("could not link {webid}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `unlink-webid <handle> <webid>` — the kill switch: the link goes, and
/// every credential minted for the WebID goes with it.
async fn unlink_webid(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let (Some(handle), Some(webid)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: brolly-admin unlink-webid <handle> <webid>");
        return ExitCode::FAILURE;
    };
    let Ok(user) = member(pool, handle).await else {
        return ExitCode::FAILURE;
    };
    match brolly_solid::oidc::store::unlink_webid(pool, user.id, webid).await {
        Ok(true) => {
            println!("{handle}\t{webid}");
            eprintln!("unlinked; every credential minted for this WebID is retired");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            eprintln!("{webid} is not linked to {handle}");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("could not unlink {webid}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `webids <handle>` — the links, one per line.
async fn webids(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let Some(handle) = args.get(1) else {
        eprintln!("usage: brolly-admin webids <handle>");
        return ExitCode::FAILURE;
    };
    let Ok(user) = member(pool, handle).await else {
        return ExitCode::FAILURE;
    };
    match brolly_solid::oidc::store::webids_for_user(pool, user.id).await {
        Ok(webids) => {
            for webid in webids {
                println!("{webid}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("could not list the links: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `agent-credentials <webid>` — mint a pair, print the id then the secret,
/// each alone on its line, so `read` can take them apart again.
async fn agent_credentials(pool: &sqlx::PgPool, args: &[String]) -> ExitCode {
    let Some(webid) = args.get(1) else {
        eprintln!("usage: brolly-admin agent-credentials <webid>");
        return ExitCode::FAILURE;
    };
    // The good error before the write: minting for an unlinked WebID is
    // refused by the schema too, but by then the message is a constraint's
    // name rather than an instruction.
    match brolly_solid::oidc::store::webid_link_owner(pool, webid).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            eprintln!("{webid} is not linked; run `link-webid` first");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("could not look up the link: {e}");
            return ExitCode::FAILURE;
        }
    }
    match brolly_solid::oidc::store::issue_client_credentials(pool, webid).await {
        Ok((id, secret)) => {
            println!("{id}");
            println!("{secret}");
            eprintln!("credentials minted for {webid}");
            eprintln!("this is the only time the secret is shown; only its hash is stored");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("could not mint credentials: {e}");
            ExitCode::FAILURE
        }
    }
}
