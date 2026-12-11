//! Mechanical enforcement of the crate-graph rules.
//!
//! These are the invariants that decayed last time: `app()` migrated into a
//! shared crate, adapters grew dependencies on each other, and the "core"
//! crate ended up depending on every protocol. Intention was not enough, so
//! they are tests.
//!
//! See `docs/greenfield-implementation-plan.md` §2.1 and §5.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ADAPTERS: [&str; 4] = [
    "brolly-solid",
    "brolly-atproto",
    "brolly-activitypub",
    "brolly-mastodon",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Map every workspace member to the set of `brolly-*` crates it depends on.
fn internal_deps() -> BTreeMap<String, Vec<String>> {
    let root = workspace_root();
    let ws: toml::Value = toml::from_str(
        &std::fs::read_to_string(root.join("Cargo.toml")).expect("read workspace Cargo.toml"),
    )
    .expect("parse workspace Cargo.toml");

    let members = ws["workspace"]["members"]
        .as_array()
        .expect("workspace.members");

    let mut out = BTreeMap::new();
    for m in members {
        let dir = root.join(m.as_str().expect("member path"));
        let manifest: toml::Value = toml::from_str(
            &std::fs::read_to_string(dir.join("Cargo.toml")).expect("read manifest"),
        )
        .expect("parse manifest");

        let name = manifest["package"]["name"]
            .as_str()
            .expect("package name")
            .to_string();

        let mut deps: Vec<String> = manifest
            .get("dependencies")
            .and_then(|d| d.as_table())
            .map(|t| {
                t.keys()
                    .filter(|k| k.starts_with("brolly-"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        deps.sort();
        out.insert(name, deps);
    }
    out
}

/// Every `.rs` file under any crate's `src/`.
fn source_files() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n == "target") {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs")
                && path.components().any(|c| c.as_os_str() == "src")
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&workspace_root(), &mut out);
    out
}

/// Every `.rs` file in the workspace, wherever it sits: `src/`, `tests/`,
/// `benches/`, `examples/`. `target/` is build output and the spike is
/// throwaway.
fn rust_files() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path
                    .file_name()
                    .is_some_and(|n| n == "target" || n == "spikes" || n == ".git")
                {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&workspace_root(), &mut out);
    out
}

#[test]
fn domain_has_no_internal_dependencies() {
    let deps = internal_deps();
    assert_eq!(
        deps["brolly-domain"],
        Vec::<String>::new(),
        "brolly-domain must stay dependency-free — it is the vocabulary layer"
    );
}

#[test]
fn adapters_do_not_depend_on_each_other() {
    let deps = internal_deps();
    for adapter in ADAPTERS {
        for other in ADAPTERS {
            if adapter == other {
                continue;
            }
            assert!(
                !deps[adapter].contains(&other.to_string()),
                "{adapter} depends on {other}. Adapters must not depend on each other — \
                 put the contract in brolly-domain::ports and let brolly-server inject it."
            );
        }
    }
}

#[test]
fn only_server_depends_on_more_than_one_adapter() {
    for (crate_name, deps) in internal_deps() {
        if crate_name == "brolly-server" {
            continue;
        }
        let count = deps
            .iter()
            .filter(|d| ADAPTERS.contains(&d.as_str()))
            .count();
        assert!(
            count <= 1,
            "{crate_name} depends on {count} adapters. Only brolly-server may compose adapters."
        );
    }
}

/// Crates that mean I/O. `brolly-domain` must not reach any of them: the whole
/// two-layer translation model is pure functions, which is what makes the
/// round-trip property test in `domain/tests/roundtrip.rs` possible.
///
/// This deliberately checks `domain` only. Adapters legitimately need the
/// network — Phase 7 speaks XRPC and PLC over HTTP — so *their* purity is a
/// property of the `Adapter` impl, not of the crate, and review enforces it.
#[test]
fn domain_has_no_io_dependencies() {
    let root = workspace_root();
    let manifest: toml::Value = toml::from_str(
        &std::fs::read_to_string(root.join("domain/Cargo.toml")).expect("read domain manifest"),
    )
    .expect("parse domain manifest");

    const IO: [&str; 6] = ["sqlx", "reqwest", "tokio", "oxigraph", "axum", "hyper"];

    let deps: Vec<String> = manifest
        .get("dependencies")
        .and_then(|d| d.as_table())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default();

    let offenders: Vec<_> = deps.iter().filter(|d| IO.contains(&d.as_str())).collect();
    assert!(
        offenders.is_empty(),
        "brolly-domain depends on {offenders:?}. It must stay pure — use oxrdf \
         for the term model, not oxigraph, and let the store crate own I/O."
    );
}

/// Credential parsing lives in `brolly-identity` and nowhere else.
///
/// The predecessor had four independent `Authorization`-header paths — one each
/// for Solid-OIDC, ATProtocol, Mastodon, and sessions — backed by four token
/// tables. Every handler that wanted to know who was calling reimplemented the
/// question, and the answers differed. One dispatcher produces one `Subject`;
/// this keeps it that way.
#[test]
fn only_identity_parses_credentials() {
    const CREDENTIAL_PATTERNS: [&str; 4] = [
        "strip_prefix(\"Bearer ",
        "strip_prefix(\"DPoP ",
        "TypedHeader<Authorization",
        "headers.get(\"authorization",
    ];

    let offenders: Vec<_> = source_files()
        .into_iter()
        .filter(|p| {
            // brolly-identity owns this, and the spike is throwaway.
            let s = p.to_string_lossy();
            !s.contains("/identity/") && !s.contains("/spikes/")
        })
        .filter(|p| {
            let Ok(text) = std::fs::read_to_string(p) else {
                return false;
            };
            CREDENTIAL_PATTERNS.iter().any(|pat| text.contains(pat))
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "credential parsing outside brolly-identity in {offenders:?}. \
         Take a Subject instead — see identity::subject."
    );
}

/// `CookieJar` percent-decodes cookie names; the browser enforces `__Host-`
/// on the literal one. Reading the session through the jar answers to
/// `__%48ost-brolly_session`, a name any member page can set with
/// `Domain=<apex>`, and the prefix guarantees nothing (ADR 0018, control 6).
/// The jar writes the cookie; `extract::session_token` reads it.
#[test]
fn the_session_cookie_is_never_read_through_a_decoding_parser() {
    // `parse_encoded` is the `cookie` crate's own decoding parser, reachable
    // without the jar.
    const READS: [&str; 4] = [
        ".get(SESSION_COOKIE)",
        "jar.get(",
        "jar.iter(",
        "parse_encoded",
    ];
    // By full path: a file named `auth.rs` anywhere else under `src/` is not
    // a writer.
    let server_src = workspace_root().join("server").join("src");
    let writers = [server_src.join("auth.rs"), server_src.join("account.rs")];

    let offenders: Vec<_> = source_files()
        .into_iter()
        .filter(|p| p.starts_with(&server_src))
        .filter(|p| {
            let Ok(text) = std::fs::read_to_string(p) else {
                return false;
            };
            READS.iter().any(|read| text.contains(read))
                || (text.contains("CookieJar") && !writers.contains(p))
        })
        .collect();

    assert!(
        offenders.is_empty(),
        "the session cookie read through a decoding parser in {offenders:?}. \
         Use auth::session_token."
    );
}

#[test]
fn app_is_defined_only_in_the_server_crate() {
    let offenders: Vec<_> = source_files()
        .into_iter()
        .filter(|p| {
            let Ok(text) = std::fs::read_to_string(p) else {
                return false;
            };
            text.contains("pub fn app(")
        })
        .filter(|p| !p.components().any(|c| c.as_os_str() == "server"))
        .collect();

    assert!(
        offenders.is_empty(),
        "app() must exist only in brolly-server; found in {offenders:?}. \
         This is the rule that keeps the dependency graph acyclic."
    );
}

/// Mastodon is a **projection**. It reads from stores and writes to none.
///
/// Phase 6's exit criterion states it outright: "`mastodon/` has no write path
/// to a store." The rule matters because the Mastodon API is the surface most
/// under pressure to denormalize — the predecessor's admin list could not open
/// 500 Oxigraph stores to render a table, so display names went back into
/// Postgres with a backfill job. When a projection is allowed to write, the
/// thing it writes becomes a second source of truth that nothing can retire.
///
/// A lint as well as the type system. Pod writes need a `PodWrite`, reached
/// only through `Pod::write`, so the lint looks for those names alongside the
/// store's own write functions and the raw oxigraph calls.
#[test]
fn the_mastodon_crate_never_writes_to_a_store() {
    /// Every mutation entry point in `brolly-store`, plus the raw oxigraph
    /// calls that would bypass it. Kept in sync by hand — but a *new* store
    /// mutator that this list misses is a `brolly-store` review question, and
    /// `store::write`'s own docs say there is exactly one insert.
    const MUTATORS: [&str; 14] = [
        // brolly-store's write path.
        "insert_quads",
        "insert_record",
        "replace_graph",
        "record_note",
        "forget_note",
        "index::clear",
        // A pod write (stage 5a), and the raw escape hatch.
        "PodWrite",
        ".write(|",
        "raw_store",
        // Raw oxigraph, which would sidestep canonicalization entirely.
        ".insert(",
        ".remove(",
        "clear_graph",
        ".transaction(",
        "bulk_loader",
    ];

    let mastodon_sources: Vec<_> = source_files()
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("/mastodon/"))
        .collect();

    assert!(
        !mastodon_sources.is_empty(),
        "no mastodon sources found — this lint would pass vacuously"
    );

    let mut offenders = Vec::new();
    for path in mastodon_sources {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            // `.insert(` is also how a HashMap is filled, which a translation
            // layer does constantly. Only flag it when the receiver is a store.
            let store_shaped = !line.contains(".insert(")
                || line.contains("store.insert(")
                || line.contains("Store.insert(");
            if !store_shaped {
                continue;
            }
            if let Some(found) = MUTATORS.iter().find(|m| line.contains(**m)) {
                offenders.push(format!("{}: {}", path.display(), found));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "brolly-mastodon writes to a store in {offenders:#?}. \
         It is a projection: read from pods and the index, return JSON, own \
         nothing. If a Mastodon read needs data that does not exist yet, the \
         write belongs in the adapter that owns it — see plan §3 Phase 6."
    );
}

/// The metadata graph has one owner: `store/src/resources.rs`.
///
/// Stage 5a keeps existence, containment, versions and blob pointers in
/// `urn:brolly:resources`, where no client write can reach them. Code that
/// named the graph could read or write it around `PodWrite`, and the metadata
/// would stop being true. Everything else asks `resources`.
#[test]
fn only_resources_names_the_metadata_graph() {
    const GRAPH: &str = "urn:brolly:resources";
    let owner = workspace_root().join("store/src/resources.rs");
    assert!(
        std::fs::read_to_string(&owner).is_ok_and(|text| text.contains(GRAPH)),
        "{} no longer names {GRAPH}; this rule would pass vacuously",
        owner.display()
    );

    let offenders: Vec<_> = source_files()
        .into_iter()
        .filter(|p| *p != owner && !p.to_string_lossy().contains("/spikes/"))
        .filter(|p| std::fs::read_to_string(p).is_ok_and(|text| text.contains(GRAPH)))
        .collect();

    assert!(
        offenders.is_empty(),
        "{GRAPH} is named outside store/src/resources.rs in {offenders:?}. \
         Read and write resource metadata through Pod, PodWrite and \
         ResourceRead instead."
    );
}

/// `Pod::raw_store` hands out the bare `Store`: no lock, no metadata. It exists
/// so tests can build old-layout pods. Anywhere else it's the bypass stage 5a
/// closed, so it may appear only in test and bench code, and in `store`'s own
/// source where it's defined.
#[test]
fn raw_store_is_reached_only_from_tests() {
    let store_src = workspace_root().join("store/src");
    let offenders: Vec<_> = rust_files()
        .into_iter()
        .filter(|p| !p.starts_with(&store_src))
        .filter(|p| {
            !p.components()
                .any(|c| c.as_os_str() == "tests" || c.as_os_str() == "benches")
        })
        .filter(|p| std::fs::read_to_string(p).is_ok_and(|text| text.contains("raw_store")))
        .collect();

    assert!(
        offenders.is_empty(),
        "raw_store is used outside test code in {offenders:?}. Write through \
         Pod::write, which keeps the metadata true."
    );
}

/// Records under `/~/at/` are ATProto's to write (stage 4c, H0): the store's
/// record writers are called from `brolly-atproto` alone, and from the store
/// that defines them. Anything else writing a record would bypass the commit
/// the record belongs to. Integration tests may (a fixture setting up a
/// record under a test guard, as `adapters/solid/tests/reserved_space.rs`
/// does), as `raw_store_is_reached_only_from_tests` allows them.
#[test]
fn only_the_atproto_adapter_writes_records() {
    // Built at runtime, so this file doesn't name the calls it forbids.
    let calls = ["put_record", "remove_record"].map(|method| format!(".{method}("));
    let owner = workspace_root().join("adapters/atproto/src/ingest.rs");
    assert!(
        std::fs::read_to_string(&owner)
            .is_ok_and(|text| calls.iter().all(|call| text.contains(call.as_str()))),
        "{} no longer writes records through the guard; this rule would pass vacuously",
        owner.display()
    );
    let store = workspace_root().join("store");
    let atproto = workspace_root().join("adapters/atproto");
    let offenders: Vec<_> = rust_files()
        .into_iter()
        .filter(|p| !p.starts_with(&store) && !p.starts_with(&atproto))
        .filter(|p| !p.components().any(|c| c.as_os_str() == "tests"))
        .filter(|p| {
            std::fs::read_to_string(p)
                .is_ok_and(|text| calls.iter().any(|call| text.contains(call.as_str())))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "put_record or remove_record is called outside brolly-atproto in {offenders:?}. \
         Write records through brolly_atproto::ingest."
    );
}

/// `text` without its `#[cfg(test)] mod name { ... }` blocks, braces
/// counted outside string, raw string and char literals and comments
/// ([`block_end`]). Only test modules: anything else `#[cfg(test)]` marks (a
/// helper, an impl) stays, and so does the code after a test module.
fn without_test_modules(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("#[cfg(test)]") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "#[cfg(test)]".len()..];
        let item = after.trim_start();
        let is_module = item
            .strip_prefix("mod ")
            .and_then(|m| m.split_once('{'))
            .is_some_and(|(name, _)| {
                let name = name.trim();
                !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            });
        if !is_module {
            out.push_str("#[cfg(test)]");
            rest = after;
            continue;
        }
        let open = after.find('{').expect("a module's brace");
        rest = &after[block_end(after, open)..];
    }
    out.push_str(rest);
    out
}

/// Where the block whose `{` is at `open` ends, just past its `}` (or the
/// end of `text`). Braces in string literals (`"..."`, escapes included),
/// raw strings (`r#"..."#`, any number of `#`), char literals (`'{'`,
/// `'\''`; a lifetime is not one) and comments (`//`, `/* */`, unnested)
/// aren't counted.
fn block_end(text: &str, open: usize) -> usize {
    let b = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'r' if matches!(b.get(i + 1), Some(b'"' | b'#'))
                && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) =>
            {
                let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                if b.get(i + 1 + hashes) == Some(&b'"') {
                    let close = format!("\"{}", "#".repeat(hashes));
                    let body = i + 2 + hashes;
                    i = text[body..]
                        .find(&close)
                        .map_or(b.len(), |at| body + at + close.len() - 1);
                }
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'\'' => {
                // A char literal closes within a few bytes; a lifetime
                // doesn't close at all.
                if b.get(i + 1) == Some(&b'\\') {
                    if let Some(at) = text[i + 3..].find('\'') {
                        i += 3 + at;
                    }
                } else if let Some(c) = text[i + 1..].chars().next()
                    && text[i + 1 + c.len_utf8()..].starts_with('\'')
                {
                    i += 1 + c.len_utf8();
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

#[test]
fn the_guard_rule_skips_test_modules_and_nothing_else() {
    let open = format!("{}::open(", "StoreManager");
    let text = format!(
        "fn a() {{}}\n#[cfg(test)]\nfn helper() {{ {open}x); }}\n\
         #[cfg(test)]\nmod tests {{ fn t() {{ if x {{ {open}y); }} }} }}\n\
         fn after() {{ {open}z); }}\n"
    );
    let code = without_test_modules(&text);
    assert_eq!(code.matches(&open).count(), 2, "{code}");
    assert!(code.contains("helper") && code.contains("after"), "{code}");
    assert!(!code.contains("fn t()"), "{code}");
}

#[test]
fn the_guard_rules_brace_count_skips_literals_and_comments() {
    // Braces in a test module's strings, chars and comments don't end it
    // early (leaving test code in) or late (taking the code after it out).
    let open = format!("{}::open(", "StoreManager");
    let text = format!(
        "#[cfg(test)]\nmod tests {{\n\
         fn t<'a>(x: &'a str) {{ let _ = \"}} \\\" }}\"; let _ = '}}'; let _ = '\\'';\n\
         let _ = r#\"}} \" }}\"#; // }} a comment\n\
         /* }} a block comment */ {open}y); }}\n}}\n\
         fn after() {{ {open}z); }}\n"
    );
    let code = without_test_modules(&text);
    assert_eq!(code.trim(), format!("fn after() {{ {open}z); }}"), "{text}");
}

/// The reserved-space guard is opt-in per `StoreManager` (stage 4c, H0), so
/// a store opened without it is a silent bypass: Solid writes to records
/// succeed, and relocation refuses the pod. Outside tests, every
/// `StoreManager::open(` installs the guard in the same statement
/// (`brolly_server::open_stores` is the one that does). `store/` defines
/// it; benches and examples measure the store alone.
#[test]
fn every_store_opened_outside_tests_has_the_guard() {
    let open = format!("{}::open(", "StoreManager");
    let guard = ".with_reserved(";
    let store = workspace_root().join("store");
    let mut opened = 0;
    let mut offenders = Vec::new();
    let spikes = workspace_root().join("spikes");
    for path in source_files() {
        if path.starts_with(&store) || path.starts_with(&spikes) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let code = without_test_modules(&text);
        for (at, _) in code.match_indices(&open) {
            opened += 1;
            let statement = code[at..].split(';').next().unwrap_or_default();
            if !statement.contains(guard) {
                offenders.push(format!("{}:{at}", path.display()));
            }
        }
    }
    assert!(
        opened > 0,
        "no store is opened outside tests; this rule would pass vacuously"
    );
    assert!(
        offenders.is_empty(),
        "a StoreManager is opened without the ATProto guard at {offenders:?}. \
         Open the stores with brolly_server::open_stores."
    );
}
