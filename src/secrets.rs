//! Secrets read from setec (DEV-2787, parent DEV-2546).
//!
//! On attic the gallery joins the tailnet in-process as its own ephemeral
//! node (`SETEC_TRANSPORT=tailnet`, keyless via its lanyard workload
//! identity) and loads [`AppSecrets`] at boot, failing fast if setec is
//! unreachable, a grant is missing, or a required secret is absent. When
//! `SETEC_SERVER` is set, every secret value comes from the store; the
//! matching env vars are not consulted.
//!
//! Values are resolved once at boot: rotating a setec value needs a
//! restart. The refresher spawned in `serve` is a liveness mechanism (and
//! the hook for future value consumers), not live rotation — on the
//! tailnet transport, three consecutive all-failed refresh rounds end the
//! process so the platform restarts it and it rejoins.
//!
//! Every value is trimmed of surrounding whitespace before use, matching
//! the old `setec-exec` wrapper (whose `$(...)` dropped trailing
//! newlines). A required secret that is empty after trimming fails the
//! load; an optional one counts as absent.
//!
//! Not part of this surface, by design: the `EYES_*` names (cja's eyes
//! layer no-ops when its env IDs are unset, so they are dropped — the
//! `attic/fluoddity/eyes-*` setec values become unused; deletion is
//! DEV-2645) and `POSTHOG_PROJECT_TOKEN` (read by cja from env; a Compose
//! literal in the infra repo).
//!
//! Without `SETEC_SERVER` (local dev, tests, CI, and the env-launcher
//! Compose until the cutover) [`load_from_env`] returns `None` and the
//! app reads its secrets from env vars exactly as before.

use cja::color_eyre::eyre::WrapErr as _;
use cja_secret::{Secret, SecretStore, Secrets, SetecConfig};

pub use cja_secret::Refresher;

#[derive(Clone, Secrets)]
pub struct AppSecrets {
    /// Base64 cookie-signing key (≥32 decoded bytes). Required.
    #[secret("attic/fluoddity/cookie-key")]
    pub cookie_key: Secret<String>,

    /// Postgres connection string. Required.
    #[secret("attic/fluoddity/database-url")]
    pub database_url: Secret<String>,

    /// Gallery bot account handle. Required.
    #[secret("attic/fluoddity/bot-handle")]
    pub bot_handle: Secret<String>,

    /// Gallery bot account password. Required.
    #[secret("attic/fluoddity/bot-password")]
    pub bot_password: Secret<String>,

    /// Bunny Storage endpoint for a non-default region. Required.
    #[secret("attic/fluoddity/bunny-storage-endpoint")]
    pub bunny_storage_endpoint: Secret<String>,

    /// Bunny Storage zone read-write password. Required.
    #[secret("attic/fluoddity/bunny-storage-key")]
    pub bunny_storage_key: Secret<String>,

    /// Bunny Storage zone name. Required.
    #[secret("attic/fluoddity/bunny-storage-zone")]
    pub bunny_storage_zone: Secret<String>,

    /// Pull-zone base URL in front of the vault. Absent means the site
    /// keeps serving from the Bluesky CDN.
    #[secret("attic/fluoddity/media-base-url")]
    pub media_base_url: Option<Secret<String>>,

    /// Base64-wrapped P-256 private key for OAuth `private_key_jwt`.
    /// Required.
    #[secret("attic/fluoddity/oauth-private-key")]
    pub oauth_private_key: Secret<String>,
}

/// Loads [`AppSecrets`] from setec when `SETEC_SERVER` is set; `None`
/// otherwise.
pub async fn load_from_env() -> cja::Result<Option<(AppSecrets, Refresher)>> {
    load_if_configured(
        std::env::var_os("SETEC_SERVER").is_some(),
        SetecConfig::from_env,
    )
    .await
}

/// The `SETEC_SERVER` gate, with presence and the config source passed in
/// so tests can drive both sides without touching process env.
async fn load_if_configured(
    setec_configured: bool,
    config: impl FnOnce() -> Result<SetecConfig, cja_secret::Error>,
) -> cja::Result<Option<(AppSecrets, Refresher)>> {
    if !setec_configured {
        tracing::info!("SETEC_SERVER not set, reading secrets from env");
        return Ok(None);
    }
    let config = config().wrap_err("Invalid setec config")?;
    let store = SecretStore::connect(config)
        .await
        .wrap_err("Failed to connect to setec")?;
    load(store).await.map(Some)
}

/// Loads [`AppSecrets`] from an already-connected store, validating every
/// required secret and logging which optional secrets are present. Never
/// logs a value.
pub async fn load(store: SecretStore) -> cja::Result<(AppSecrets, Refresher)> {
    let (secrets, refresher) = store
        .load::<AppSecrets>()
        .await
        .wrap_err("Failed to load secrets from setec")?;
    required_value(&secrets.cookie_key)?;
    required_value(&secrets.database_url)?;
    required_value(&secrets.bot_handle)?;
    required_value(&secrets.bot_password)?;
    required_value(&secrets.bunny_storage_endpoint)?;
    required_value(&secrets.bunny_storage_key)?;
    required_value(&secrets.bunny_storage_zone)?;
    required_value(&secrets.oauth_private_key)?;
    tracing::info!(
        media_base_url = presence(secrets.media_base_url.as_ref()),
        "Gallery secrets loaded from setec"
    );
    Ok((secrets, refresher))
}

/// A cookie key built from a setec value, never generated: ASCII
/// whitespace is stripped (openssl base64 wraps at 64 characters), the
/// rest is base64-decoded, and at least 32 decoded bytes are required —
/// `Key::derive_from` panics below 32, so a malformed value must fail
/// here instead. There is no fallback: a restart-safe cookie key is a
/// required secret.
pub fn cookie_key_from_value(value: &str) -> cja::Result<cja::server::cookies::CookieKey> {
    use base64::Engine as _;
    let value = value.split_ascii_whitespace().collect::<String>();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(value.as_bytes())
        .wrap_err("cookie key is not valid base64")?;
    if decoded.len() < 32 {
        return Err(cja::color_eyre::eyre::eyre!(
            "cookie key decodes to {} bytes; it must be at least 32",
            decoded.len()
        ));
    }
    Ok(cja::server::cookies::CookieKey(
        tower_cookies::Key::derive_from(&decoded),
    ))
}

/// `present`/`missing` for an optional secret, for logs. Never the value.
fn presence<T>(secret: Option<&Secret<T>>) -> &'static str {
    if secret.is_some() {
        "present"
    } else {
        "missing"
    }
}

/// A secret's current value, trimmed of surrounding whitespace; `None`
/// when nothing is left.
fn trimmed(secret: &Secret<String>) -> Option<String> {
    let value = secret.current();
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// The trimmed current value of a required secret. Empty after trimming is
/// an error naming the setec secret, never its value.
pub fn required_value(secret: &Secret<String>) -> cja::Result<String> {
    trimmed(secret)
        .ok_or_else(|| cja::color_eyre::eyre::eyre!("setec secret {} is empty", secret.name()))
}

/// The trimmed current value of an optional secret; empty after trimming
/// counts as absent.
pub fn optional_value(secret: Option<&Secret<String>>) -> Option<String> {
    secret.and_then(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cja_secret::FakeSetec;

    const COOKIE_KEY: &str = "attic/fluoddity/cookie-key";
    const DATABASE_URL: &str = "attic/fluoddity/database-url";
    const BOT_HANDLE: &str = "attic/fluoddity/bot-handle";
    const BOT_PASSWORD: &str = "attic/fluoddity/bot-password";
    const BUNNY_STORAGE_ENDPOINT: &str = "attic/fluoddity/bunny-storage-endpoint";
    const BUNNY_STORAGE_KEY: &str = "attic/fluoddity/bunny-storage-key";
    const BUNNY_STORAGE_ZONE: &str = "attic/fluoddity/bunny-storage-zone";
    const MEDIA_BASE_URL: &str = "attic/fluoddity/media-base-url";
    const OAUTH_PRIVATE_KEY: &str = "attic/fluoddity/oauth-private-key";

    const REQUIRED: [(&str, &[u8]); 8] = [
        (COOKIE_KEY, b"cookie-key-not-used-here"),
        (DATABASE_URL, b"postgres://setec-db/paperclips_gallery"),
        (BOT_HANDLE, b"gallery.bsky.social"),
        (BOT_PASSWORD, b"setec-bot-password"),
        (BUNNY_STORAGE_ENDPOINT, b"https://storage.bunnycdn.com/"),
        (BUNNY_STORAGE_KEY, b"setec-storage-key"),
        (BUNNY_STORAGE_ZONE, b"paperclips-vault"),
        (OAUTH_PRIVATE_KEY, b"setec-oauth-key-b64"),
    ];

    fn full_store() -> FakeSetec {
        FakeSetec::new(REQUIRED.into_iter().chain([(
            MEDIA_BASE_URL,
            b"https://media.fluoddity.observer".as_slice(),
        )]))
    }

    #[tokio::test]
    async fn every_store_value_lands_in_its_field() {
        let (secrets, _refresher) = load(full_store().store()).await.unwrap();
        assert_eq!(
            secrets.database_url.current().as_str(),
            "postgres://setec-db/paperclips_gallery"
        );
        assert_eq!(
            secrets.cookie_key.current().as_str(),
            "cookie-key-not-used-here"
        );
        assert_eq!(secrets.bot_handle.current().as_str(), "gallery.bsky.social");
        assert_eq!(
            secrets.bot_password.current().as_str(),
            "setec-bot-password"
        );
        assert_eq!(
            secrets.bunny_storage_endpoint.current().as_str(),
            "https://storage.bunnycdn.com/"
        );
        assert_eq!(
            secrets.bunny_storage_key.current().as_str(),
            "setec-storage-key"
        );
        assert_eq!(
            secrets.bunny_storage_zone.current().as_str(),
            "paperclips-vault"
        );
        assert_eq!(
            secrets.oauth_private_key.current().as_str(),
            "setec-oauth-key-b64"
        );
        assert_eq!(
            optional_value(secrets.media_base_url.as_ref()).as_deref(),
            Some("https://media.fluoddity.observer")
        );
    }

    #[tokio::test]
    async fn the_optional_media_base_url_may_be_absent() {
        let (secrets, _refresher) = load(FakeSetec::new(REQUIRED).store()).await.unwrap();
        assert!(secrets.media_base_url.is_none());
        assert_eq!(optional_value(secrets.media_base_url.as_ref()), None);
    }

    #[tokio::test]
    async fn a_missing_required_secret_fails_the_load() {
        // One incomplete fake per missing secret: the load error must be the
        // store's NotFound for that name, not a later consumer.
        for missing in REQUIRED.map(|(name, _)| name) {
            let fake = FakeSetec::new(REQUIRED.into_iter().filter(|(name, _)| *name != missing));
            let error = load(fake.store()).await.err().unwrap();
            let chain = format!("{error:#}");
            assert!(
                chain.contains("Failed to load secrets from setec"),
                "{chain}"
            );
            assert!(
                chain.contains(&format!("secret {missing:?}")),
                "{missing} missing: {chain}"
            );
            assert!(chain.contains("secret not found"), "{chain}");
        }
    }

    #[tokio::test]
    async fn unset_setec_server_keeps_the_env_path() {
        let outcome = load_if_configured(false, || -> Result<SetecConfig, _> {
            panic!("the env path must not build a setec config")
        })
        .await
        .unwrap();
        assert!(outcome.is_none());
    }

    #[tokio::test]
    async fn set_setec_server_goes_to_the_store() {
        // The gate's other side: once configured, the app must reach for
        // setec (and fail on the injected config here) instead of falling
        // back to env.
        let error = load_if_configured(true, || {
            Err(cja_secret::Error::Config("no setec in tests".into()))
        })
        .await
        .err()
        .unwrap();
        assert!(
            format!("{error:#}").contains("Invalid setec config"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn store_values_reach_each_config_constructor() {
        let oauth_key = crate::auth::generate_private_key().unwrap();
        let fake = FakeSetec::new(
            REQUIRED
                .into_iter()
                .filter(|(name, _)| *name != OAUTH_PRIVATE_KEY)
                .chain([
                    (OAUTH_PRIVATE_KEY, oauth_key.as_bytes()),
                    (
                        MEDIA_BASE_URL,
                        b"https://media.fluoddity.observer".as_slice(),
                    ),
                ]),
        );
        let (secrets, _refresher) = load(fake.store()).await.unwrap();

        // Bot credentials (cron jobs + bot-once/bot-weekly).
        let bot = crate::bot::BotConfig::from_values(
            &required_value(&secrets.bot_handle).unwrap(),
            &required_value(&secrets.bot_password).unwrap(),
        );
        assert_eq!(bot.handle, "gallery.bsky.social");
        assert_eq!(bot.password, "setec-bot-password");

        // Bunny vault (media subcommands + serve).
        let bunny = crate::storage::BunnyConfig::from_values(
            Some(&required_value(&secrets.bunny_storage_zone).unwrap()),
            Some(&required_value(&secrets.bunny_storage_key).unwrap()),
            Some(required_value(&secrets.bunny_storage_endpoint).unwrap()),
        )
        .unwrap();
        assert_eq!(bunny.zone, "paperclips-vault");
        assert_eq!(bunny.access_key, "setec-storage-key");
        assert_eq!(bunny.endpoint, "https://storage.bunnycdn.com");

        // Media base URL (serve).
        assert_eq!(
            crate::storage::media_base_from_value(
                optional_value(secrets.media_base_url.as_ref()).as_deref()
            )
            .as_deref(),
            Some("https://media.fluoddity.observer")
        );

        // OAuth private key (serve, via OauthMode::from_values's parser).
        crate::auth::parse_private_key(&required_value(&secrets.oauth_private_key).unwrap())
            .unwrap();
    }

    #[tokio::test]
    async fn store_values_are_trimmed_like_the_wrapper() {
        let fake = FakeSetec::new([
            (COOKIE_KEY, b"cookie-key-not-used-here".as_slice()),
            (
                DATABASE_URL,
                b"postgres://setec-db/paperclips_gallery\n".as_slice(),
            ),
            (BOT_HANDLE, b" gallery.bsky.social\n".as_slice()),
            (BOT_PASSWORD, b"setec-bot-password\r\n".as_slice()),
            (
                BUNNY_STORAGE_ENDPOINT,
                b" https://storage.bunnycdn.com/ ".as_slice(),
            ),
            (BUNNY_STORAGE_KEY, b"setec-storage-key\n".as_slice()),
            (BUNNY_STORAGE_ZONE, b"paperclips-vault\n".as_slice()),
            (OAUTH_PRIVATE_KEY, b"setec-oauth-key-b64\n".as_slice()),
            (
                MEDIA_BASE_URL,
                b"https://media.fluoddity.observer\n".as_slice(),
            ),
        ]);
        let (secrets, _refresher) = load(fake.store()).await.unwrap();
        assert_eq!(
            required_value(&secrets.database_url).unwrap(),
            "postgres://setec-db/paperclips_gallery"
        );
        assert_eq!(
            required_value(&secrets.bot_handle).unwrap(),
            "gallery.bsky.social"
        );
        assert_eq!(
            optional_value(secrets.media_base_url.as_ref()).as_deref(),
            Some("https://media.fluoddity.observer")
        );
    }

    #[tokio::test]
    async fn a_whitespace_only_required_secret_fails_the_load() {
        for (blank, other) in [(DATABASE_URL, COOKIE_KEY), (BOT_PASSWORD, COOKIE_KEY)] {
            let fake = FakeSetec::new(
                REQUIRED
                    .into_iter()
                    .filter(|(name, _)| *name != blank && *name != other)
                    .chain([
                        (blank, b" \r\n\t".as_slice()),
                        (other, b"leak-canary-7f3a".as_slice()),
                    ]),
            );
            let error = load(fake.store()).await.err().unwrap();
            let chain = format!("{error:#}");
            assert!(chain.contains(blank), "{blank} blank: {chain}");
            assert!(chain.contains("is empty"), "{chain}");
            assert!(
                !chain.contains("leak-canary"),
                "secret value leaked: {chain}"
            );
        }
    }

    #[tokio::test]
    async fn a_whitespace_only_optional_secret_counts_as_absent() {
        let fake = FakeSetec::new(
            REQUIRED
                .into_iter()
                .chain([(MEDIA_BASE_URL, b" \n".as_slice())]),
        );
        let (secrets, _refresher) = load(fake.store()).await.unwrap();
        assert_eq!(optional_value(secrets.media_base_url.as_ref()), None);
    }

    #[tokio::test]
    async fn cookie_keys_derive_deterministically() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode([7u8; 64]);
        let first = cookie_key_from_value(&encoded).unwrap();
        let second = cookie_key_from_value(&encoded).unwrap();
        // `Key` has no `PartialEq`, so compare master-key bytes; equality
        // rules out a silent `generate()` fallback.
        assert_eq!(first.0.master(), second.0.master());

        // openssl-style wrapped base64 resolves to the same key.
        let (head, tail) = encoded.split_at(64);
        let wrapped = format!("{head}\n{tail}");
        let from_wrapped = cookie_key_from_value(&wrapped).unwrap();
        assert_eq!(first.0.master(), from_wrapped.0.master());
    }

    #[tokio::test]
    async fn a_malformed_cookie_key_fails_instead_of_panicking() {
        use base64::Engine as _;
        // Below the 32-byte floor `Key::derive_from` would panic; 31 fails,
        // 32 succeeds.
        let short = base64::engine::general_purpose::STANDARD.encode([7u8; 31]);
        let error = cookie_key_from_value(&short).err().unwrap();
        assert!(
            format!("{error:#}").contains("decodes to 31 bytes"),
            "{error:#}"
        );
        let minimum = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        assert!(cookie_key_from_value(&minimum).is_ok());

        // Not base64 at all.
        assert!(cookie_key_from_value("!!!not-base64!!!").is_err());
        // Empty after whitespace-stripping decodes to 0 bytes.
        assert!(cookie_key_from_value(" \n ").is_err());
    }

    #[tokio::test]
    async fn a_store_cookie_value_builds_a_real_key() {
        use base64::Engine as _;
        let encoded = base64::engine::general_purpose::STANDARD.encode([7u8; 64]);
        let fake = FakeSetec::new(
            REQUIRED
                .into_iter()
                .filter(|(name, _)| *name != COOKIE_KEY)
                .chain([(COOKIE_KEY, encoded.as_bytes())]),
        );
        let (secrets, _refresher) = load(fake.store()).await.unwrap();
        let from_store = cookie_key_from_value(&secrets.cookie_key.current()).unwrap();
        let direct = cookie_key_from_value(&encoded).unwrap();
        assert_eq!(from_store.0.master(), direct.0.master());
    }
}
