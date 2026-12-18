//! HTTP service entrypoint.

use std::net::SocketAddr;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before anything can build a reqwest client: with `rustls-no-provider`,
    // building one without a provider panics. It comes before logging too,
    // so no future edit can add a client above it.
    brolly_server::tls::install_crypto_provider();

    // Structured logging from the first line. No `println!` anywhere in the
    // workspace — the lint denies it (implementation plan §5).
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // The vendored lexicons are parsed here, before anything else is
    // opened, so a tree that does not load stops the boot with a clear
    // error rather than refusing the first write (stage 4a, Decision C).
    if let Err(e) = brolly_atproto::lexicon::vendored() {
        tracing::error!(error = %e, "the vendored lexicons did not load");
        return Err(e.into());
    }

    // Absent unless asked for, so a local instance does not try to publish
    // test identities to the real PLC directory. Built here, before the
    // database, so a host with no CA bundle fails at once with a clear error
    // and a non-zero exit, not a panic after migrations have run.
    let plc_client = if std::env::var("BROLLY_PLC_SUBMIT").is_ok_and(|v| v == "1" || v == "true") {
        match brolly_server::tls::https_client() {
            Ok(client) => Some(client),
            Err(e) => {
                tracing::error!(error = %e, "BROLLY_PLC_SUBMIT is set but the HTTPS client cannot be built");
                return Err(e.into());
            }
        }
    } else {
        None
    };

    let static_dir =
        std::env::var("BROLLY_STATIC_DIR").unwrap_or_else(|_| "server/static".to_string());
    let port: u16 = std::env::var("BROLLY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://postgres:postgres@localhost/brolly".to_string());
    let pool = sqlx::PgPool::connect(&database_url).await?;
    brolly_identity::db::MIGRATOR.run(&pool).await?;

    // An instance with no accounts has no way to make one: registration needs
    // an invite and invites need an admin. This breaks that cycle, and is a
    // no-op on every start after the first person registers.
    brolly_server::admin::bootstrap(&pool).await?;

    // Stage 4c, H10: when records moved under /~/at/. Recorded once, by the
    // first start of Rollout 3, from this host's clock (the clock that
    // stamps `modified`), before serving; every later start reads it.
    let layout_cutover_ms =
        brolly_atproto::layout::cutover(&pool, brolly_atproto::layout::now_ms()).await?;

    // Media's switch (stage 4d, P11), read once. The first start with it on
    // records the cutover and schedules every member's backfill (P10).
    let media_sync = brolly_server::media::MEDIA_SYNC;
    if media_sync {
        brolly_server::media::cutover(&pool).await?;
    }

    // Mastodon Tier 1's switch (spec 2026-12-17, T15), read once.
    let mastodon_tier_1 = brolly_server::social::MASTODON_TIER_1;
    tracing::info!(mastodon_tier_1, "Mastodon Tier 1");

    // Instance moderation's switch (spec 2026-12-18, M10), read once.
    let instance_moderation = brolly_server::moderation::INSTANCE_MODERATION;
    tracing::info!(instance_moderation, "instance moderation");

    // Tiers 2–3 and the Bluesky account items (spec 2026-12-18, S1), read
    // once. The three Mastodon switches need Tier 1: they render through its
    // path and filter through its blocks and mutes.
    let mastodon_tier_2 = brolly_server::tier_2::MASTODON_TIER_2 && mastodon_tier_1;
    tracing::info!(mastodon_tier_2, "Mastodon Tier 2");
    let mastodon_streaming = brolly_server::streaming::MASTODON_STREAMING && mastodon_tier_1;
    tracing::info!(mastodon_streaming, "Mastodon streaming");
    let mastodon_push = brolly_server::push::MASTODON_PUSH && mastodon_tier_1;
    tracing::info!(mastodon_push, "Mastodon Web Push");
    let bluesky_account = brolly_server::bluesky_account::BLUESKY_ACCOUNT;
    tracing::info!(bluesky_account, "Bluesky account items");

    let data_dir = std::env::var("BROLLY_DATA_DIR").unwrap_or_else(|_| "data".to_string());
    // The ATProto layout's guard installed (stage 4c, H0).
    let stores = brolly_server::open_stores(
        &data_dir,
        // Working-set estimate, to be revised from a hit-rate metric — an LRU
        // miss costs ~8ms against ~0.5us for a hit (ADR 0006).
        500, 3600,
    )?;
    // And asked, before anything is served: a guard that doesn't reserve a
    // record's position would let Solid write records past XRPC (H0), so the
    // server refuses to start rather than run without it. The same probe
    // relocation asks of each pod.
    if !brolly_atproto::layout::stores_are_guarded(&stores) {
        return Err(
            "the stores opened without the ATProto layout's guard: a record's place \
                    under /~/at/ is not reserved, so the server will not start (stage 4c, H0)"
                .into(),
        );
    }

    // Loaded once, not per request: it signs and verifies on every token
    // operation. Generated on first start and reused forever after — rotating
    // it would invalidate every live access token.
    let provider_key = brolly_solid::oidc::store::load_or_create_key(&pool).await?;

    // The instance is an agent (D4): it owns the shared inbox and the
    // cross-user index, and it signs its own outbound delivery. Created on
    // first start and never regenerated — the public key is published in the
    // actor document and cached by every instance that has seen us.
    let instance_actor =
        brolly_identity::instance::load_or_create(&pool, brolly_activitypub::keys::generate)
            .await?;

    // The DPoP nonce secret (stage 2, C): the HMAC key behind the time-bucketed
    // nonces the ATProtocol profile requires. One row, created on first start
    // and never rotated — rotation would invalidate every nonce in flight for
    // no gain, since a client that gets a fresh one simply retries.
    let dpop_nonce_secret = brolly_identity::dpop::load_or_create_nonce_secret(&pool).await?;

    let base_domain =
        std::env::var("BROLLY_BASE_DOMAIN").unwrap_or_else(|_| "brolly.test".to_string());

    // The one upload limit (spec 4, H3): read here, with the rest of the env
    // config, before the state is built — the router's `DefaultBodyLimit` is
    // wired from it at composition. Defaults to the same constant the
    // instance configuration advertises, so an operator who sets nothing gets
    // a limit that matches the advertisement.
    let max_upload_bytes = std::env::var("BROLLY_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(brolly_domain::media::MAX_UPLOAD_BYTES);
    // And the pod's quota, the same way.
    let pod_quota_bytes = std::env::var("BROLLY_POD_QUOTA_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(brolly_domain::media::DEFAULT_POD_QUOTA_BYTES);
    // And `uploadBlob`'s limit (stage 4d, P4), the same way.
    let max_blob_bytes = std::env::var("BROLLY_MAX_BLOB_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(brolly_domain::media::DEFAULT_MAX_BLOB_BYTES);

    // A development switch (ADR 0023): the WebID fetcher may read plain
    // `http://` documents from loopback and private addresses, so an agent
    // served on the developer's machine can be linked. Loud, every start.
    let local_webids = brolly_server::client_metadata::local_webids_from_env();
    if local_webids {
        tracing::warn!(
            variable = brolly_server::client_metadata::LOCAL_WEBIDS_VAR,
            "development only, never in production: WebID documents may be fetched over \
             plain http and from loopback and private addresses"
        );
    }
    let fetchers = brolly_server::client_metadata::Fetchers::new(local_webids)?;

    let state = brolly_server::AppState {
        limiter: std::sync::Arc::new(brolly_server::ratelimit::Limiter::new()),
        pool,
        base_domain: base_domain.clone(),
        // Falls back to the domain rather than to a brand: an operator who
        // never sets this gets an instance that names itself honestly.
        instance_name: std::env::var("BROLLY_INSTANCE_NAME")
            .ok()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(base_domain),
        instance_description: std::env::var("BROLLY_INSTANCE_DESCRIPTION")
            .ok()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| "A private community server.".to_string()),
        source_url: std::env::var("BROLLY_SOURCE_URL")
            .unwrap_or_else(|_| brolly_server::SOURCE_URL_DEFAULT.to_string()),
        terms_url: std::env::var("BROLLY_TERMS_URL")
            .ok()
            .filter(|s| !s.is_empty()),
        privacy_url: std::env::var("BROLLY_PRIVACY_URL")
            .ok()
            .filter(|s| !s.is_empty()),
        // A deployment's theme override, if it ships one: `theme.css` in the
        // static dir, COPYed in by a derived image. `is_file`, not `exists`:
        // a botched bind mount creates a *directory* at the target, and a
        // deployment that thinks it is themed rendering unthemed is a
        // confusing failure — loud here, with the path, like a bad
        // BROLLY_WWW_REDIRECT.
        theme_css: {
            let path = std::path::Path::new(&static_dir).join("theme.css");
            if path.exists() && !path.is_file() {
                tracing::error!(
                    path = %path.display(),
                    "theme.css exists but is not a regular file"
                );
                return Err("theme.css exists but is not a regular file".into());
            }
            path.is_file()
        },
        // Off by default: an open registration door is a public deployment's
        // decision, not a private community's default. Read here with the rest
        // of the door's config; the form and the account-creation API both
        // read it from the state.
        public_registration: std::env::var("BROLLY_PUBLIC_REGISTRATION")
            .is_ok_and(|v| v == "1" || v == "true"),
        // `www` points wherever the deployment says, or nowhere. Validated
        // here rather than in the middleware so a typo is a startup failure
        // with the offending value in the log, not a 500 on every request to
        // the host.
        www_redirect: match std::env::var("BROLLY_WWW_REDIRECT") {
            Ok(value) => match brolly_server::parse_www_redirect(&value) {
                Ok(base) => Some(base),
                Err(reason) => {
                    tracing::error!(
                        value = %value,
                        reason = %reason,
                        "BROLLY_WWW_REDIRECT is not a usable redirect base"
                    );
                    return Err(reason.into());
                }
            },
            Err(_) => None,
        },
        // The app in front of this instance, if any. Each URL validated here,
        // so a typo stops the start with the value in the log.
        front_end: brolly_server::FrontEnd {
            home: front_end_url("BROLLY_HOME_URL")?,
            signup: front_end_url("BROLLY_SIGNUP_URL")?,
            account_home: front_end_url("BROLLY_ACCOUNT_HOME")?,
            service_token_hash: service_token_hash()?,
        },
        max_upload_bytes,
        pod_quota_bytes,
        member_locks: Default::default(),
        // The one switch (stage 4c, Decision G); tests set it per harness.
        one_write_path: brolly_server::record_write::ONE_WRITE_PATH,
        // One profile's switch (stage 4c, part e, P7).
        profile_sync: brolly_server::profile_sync::PROFILE_SYNC,
        // Media's switch (stage 4d, P11).
        media_sync,
        // Mastodon Tier 1's switch (spec T15).
        mastodon_tier_1,
        // Instance moderation's switch (spec M10).
        instance_moderation,
        mastodon_tier_2,
        mastodon_streaming,
        mastodon_push,
        bluesky_account,
        events: brolly_server::social::events(),
        streaming: Default::default(),
        #[cfg(feature = "test-hooks")]
        push_client: None,
        #[cfg(feature = "test-hooks")]
        handle_resolver: None,
        limited_cache: Default::default(),
        directory: brolly_server::social::Directory::default(),
        max_blob_bytes,
        relocations: Default::default(),
        layout_cutover_ms,
        stores: std::sync::Arc::new(stores),
        provider_key: std::sync::Arc::new(provider_key),
        instance_actor: std::sync::Arc::new(instance_actor),
        dpop_nonce_secret,
        commits: tokio::sync::broadcast::channel(
            // Bounded: a consumer that falls this far behind is dropped and
            // reconnects with its cursor, which is cheaper than letting one
            // slow reader grow the buffer without limit.
            1024,
        )
        .0,
        plc_client,
        // The AppView proxy (stage 3, D): off unless both variables are set.
        appview: brolly_server::appview::AppView::from_env()?.map(std::sync::Arc::new),
        // Every network fetch for a document a caller named — client
        // metadata, key sets, issuer discovery, WebID documents — over the
        // hardened transport, public HTTPS only. `local_webids` widens the
        // WebID fetcher alone, for development (ADR 0023).
        clients: std::sync::Arc::new(fetchers.clients),
        client_jwks: std::sync::Arc::new(fetchers.client_jwks),
        solid_clients: std::sync::Arc::new(fetchers.solid_clients),
        issuer_discovery: std::sync::Arc::new(fetchers.issuer_discovery),
        issuer_jwks: std::sync::Arc::new(fetchers.issuer_jwks),
        webid_documents: std::sync::Arc::new(fetchers.webid_documents),
    };

    // Spec U4, once per index: unlisted posts indexed before the fix come off
    // the public timeline before anything is served. A failure is logged and
    // the start goes on: the rows are what production served yesterday, and
    // the next start retries (the marker is written only on success).
    match brolly_server::mastodon_api::sweep_unlisted(&state).await {
        Ok(0) => {}
        Ok(forgotten) => tracing::info!(forgotten, "unlisted posts taken off the public timeline"),
        Err(error) => tracing::error!(%error, "the unlisted sweep failed; retried next start"),
    }

    // Mastodon Tier 1 (spec T5, T15): the reply index is built once, before
    // listening, with the switch on; off, its marker is cleared so the next
    // start with it on rebuilds what was composed meanwhile.
    if state.mastodon_tier_1 {
        if let Err(error) = brolly_server::social::backfill_replies(&state).await {
            tracing::error!(%error, "the reply backfill failed; retried next start");
        }
    } else {
        brolly_server::social::forget_backfill_marker(&state);
    }

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, static_dir, "brolly-server listening");

    // The shared firehose listener (1, G): one dedicated connection, taken
    // from the pool and held for the process's lifetime, turning any
    // process's committed events into this process's broadcasts. Spawned
    // before the server accepts connections, so no subscriber can attach
    // before the listener does.
    tokio::spawn(brolly_atproto::firehose::listen(
        state.pool.clone(),
        state.commits.clone(),
    ));

    // The recovery pass (stage 4c, H4): once now, then every minute. After
    // the bind, so a slow first pass can't fail a healthcheck; it repairs
    // lost announcements with one #sync and catches up pods left behind
    // their mirror.
    brolly_server::recovery::spawn(state.clone());
    // Mastodon Web Push (spec 2026-12-18, T14): the key is made on first
    // start with the switch on, and the worker listens on the bus.
    if state.mastodon_push {
        if let Err(e) = brolly_server::push::vapid(&state.pool).await {
            tracing::error!(error = %e, "making the VAPID key failed");
        }
        brolly_server::push::spawn(state.clone());
    }

    // `requestCrawl` (stage 3, E): off unless `BROLLY_RELAY_URL` is set.
    // After the bind, so a relay that crawls straight back finds the port
    // listening; in its own task, so a relay that is down never delays the
    // start — it retries with capped backoff until one invitation lands.
    if let Some(relay) = brolly_server::relay::Relay::from_env()? {
        let hostname = state.base_domain.clone();
        tokio::spawn(async move {
            relay
                .announce(&hostname, brolly_server::relay::Backoff::default())
                .await;
        });
    }

    // With the peer address, so the rate limits have a key when no proxy is
    // in front of the deployment to report one.
    axum::serve(
        listener,
        brolly_server::app(state, &static_dir)
            .into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// One of the front end's URLs: unset or empty is `None`; set and unusable
/// stops the start.
fn front_end_url(name: &str) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let Ok(value) = std::env::var(name) else {
        return Ok(None);
    };
    if value.trim().is_empty() {
        return Ok(None);
    }
    match brolly_server::parse_front_end_url(value.trim()) {
        Ok(url) => Ok(Some(url)),
        Err(reason) => {
            tracing::error!(variable = name, value = %value, reason = %reason, "not a usable front-end URL");
            Err(reason.into())
        }
    }
}

/// `BROLLY_SERVICE_TOKEN`, hashed for comparison. A short token stops the
/// start: it guards account creation and deletion, so it must not be
/// guessable. `openssl rand -hex 32` makes a good one.
fn service_token_hash() -> Result<Option<String>, Box<dyn std::error::Error>> {
    let Ok(token) = std::env::var("BROLLY_SERVICE_TOKEN") else {
        return Ok(None);
    };
    let token = token.trim();
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() < 32 {
        tracing::error!("BROLLY_SERVICE_TOKEN is shorter than 32 characters");
        return Err("BROLLY_SERVICE_TOKEN is shorter than 32 characters".into());
    }
    Ok(Some(brolly_identity::db::hash_secret(token)))
}
