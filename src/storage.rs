//! The vault: Bunny Storage holds the museum's own copies of the archive —
//! PDS-pulled originals under `pds/`, artist-uploaded masters under
//! `masters/`. A pull zone in front serves them (PCG_MEDIA_BASE_URL); the
//! Bluesky CDN remains the fallback for anything the vault doesn't hold.

use anyhow::Context;

/// Bunny Edge Storage credentials. Present wherever uploads happen: the
/// pull-media host (syncing PDS originals) and the web app (masters).
pub struct BunnyConfig {
    endpoint: String,
    zone: String,
    access_key: String,
}

impl BunnyConfig {
    /// Reads PCG_BUNNY_STORAGE_ZONE + PCG_BUNNY_STORAGE_KEY (the storage
    /// zone's read-write password), and optionally
    /// PCG_BUNNY_STORAGE_ENDPOINT for a non-default storage region.
    /// `None` disables the vault entirely — everything falls back.
    pub fn from_env() -> Option<Self> {
        Self::from_values(
            std::env::var("PCG_BUNNY_STORAGE_ZONE").ok().as_deref(),
            std::env::var("PCG_BUNNY_STORAGE_KEY").ok().as_deref(),
            std::env::var("PCG_BUNNY_STORAGE_ENDPOINT").ok(),
        )
    }

    /// Build from already-resolved values (env or setec). `None` zone or
    /// key disables the vault, like `from_env`; a missing endpoint uses
    /// the default storage region.
    pub fn from_values(
        zone: Option<&str>,
        key: Option<&str>,
        endpoint: Option<String>,
    ) -> Option<Self> {
        let zone = zone?;
        let access_key = key?;
        let endpoint = endpoint.unwrap_or_else(|| "https://storage.bunnycdn.com".to_string());
        Some(Self {
            endpoint: endpoint.trim_end_matches('/').to_string(),
            zone: zone.to_owned(),
            access_key: access_key.to_owned(),
        })
    }

    fn object_url(&self, key: &str) -> String {
        format!("{}/{}/{}", self.endpoint, self.zone, key)
    }

    /// `(endpoint, zone, access_key)`, test-only: lets tests outside this
    /// module assert that store wiring lands each value in its own field
    /// (the fields are too similar to trust) while the fields themselves
    /// stay private.
    #[cfg(test)]
    pub(crate) fn parts(&self) -> (&str, &str, &str) {
        (&self.endpoint, &self.zone, &self.access_key)
    }

    /// Upload one local file to the vault. Bunny types objects by file
    /// extension on the CDN side, so keys must keep their real extensions.
    pub async fn put_file(
        &self,
        client: &reqwest::Client,
        key: &str,
        path: &std::path::Path,
    ) -> anyhow::Result<()> {
        let file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("opening {} for vault upload", path.display()))?;
        let len = file.metadata().await?.len();
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let response = client
            .put(self.object_url(key))
            .header("AccessKey", &self.access_key)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(body)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "bunny PUT {key} failed: {}",
            response.status()
        );
        Ok(())
    }
}

/// Public base URL of the pull zone in front of the vault
/// (e.g. https://media.fluoddity.observer). `None` means the site keeps
/// serving from the Bluesky CDN even if keys are recorded.
pub fn media_base_from_env() -> Option<String> {
    media_base_from_value(std::env::var("PCG_MEDIA_BASE_URL").ok().as_deref())
}

/// Build the pull-zone base from an already-resolved value (env or setec);
/// `None` means Bluesky-CDN-only serving.
pub fn media_base_from_value(value: Option<&str>) -> Option<String> {
    value.map(|u| u.trim_end_matches('/').to_string())
}

/// Vault key for a PDS-pulled original, mirroring the archive filename
/// (which already carries rkey + full cid + real extension).
pub fn pds_key(archive_file: &str) -> String {
    let name = archive_file.rsplit('/').next().unwrap_or(archive_file);
    format!("pds/{name}")
}

/// Vault key for an artist-uploaded master. One slot per specimen — a
/// re-upload replaces the previous master.
pub fn master_key(rkey: &str, ext: &str) -> String {
    format!("masters/{rkey}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pds_keys_mirror_the_archive_filename() {
        assert_eq!(
            pds_key("videos/3mabc_bafkreiverylongcid.mp4"),
            "pds/3mabc_bafkreiverylongcid.mp4"
        );
        assert_eq!(pds_key("bare.mp4"), "pds/bare.mp4");
    }

    #[test]
    fn master_keys_are_one_slot_per_specimen() {
        assert_eq!(master_key("3mabc", "mp4"), "masters/3mabc.mp4");
    }

    #[test]
    fn from_values_builds_the_vault_and_keeps_its_disable_semantics() {
        let bunny = BunnyConfig::from_values(
            Some("paperclips-vault"),
            Some("setec-storage-key"),
            Some("https://storage.bunnycdn.com/".to_string()),
        )
        .unwrap();
        assert_eq!(bunny.endpoint, "https://storage.bunnycdn.com");
        assert_eq!(bunny.zone, "paperclips-vault");
        assert_eq!(bunny.access_key, "setec-storage-key");

        // Missing endpoint falls back to the default region.
        let bunny = BunnyConfig::from_values(Some("z"), Some("k"), None).unwrap();
        assert_eq!(bunny.endpoint, "https://storage.bunnycdn.com");

        // Either credential alone disables the vault, like `from_env`.
        assert!(BunnyConfig::from_values(None, Some("k"), None).is_none());
        assert!(BunnyConfig::from_values(Some("z"), None, None).is_none());
    }

    #[test]
    fn media_base_trims_its_trailing_slash() {
        assert_eq!(
            media_base_from_value(Some("https://media.fluoddity.observer/")).as_deref(),
            Some("https://media.fluoddity.observer")
        );
        assert_eq!(media_base_from_value(None), None);
    }
}
