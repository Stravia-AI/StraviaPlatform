//! Personal management UI settings. Only the authenticated principal selects the keys.

use crate::{AdminService, identity::AdminPrincipal};
use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const KEY_PREFIX: &str = "account_preferences:";
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Maximum JSON request size: one standard base64 image plus metadata and escaping.
pub const REQUEST_LIMIT: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4 + 64 * 1024;

/// A rejected patch never changes either the preferences or the image.
#[derive(Debug, thiserror::Error)]
pub enum PreferenceError {
    #[error("The signed-in account has changed")]
    Owner,
    #[error("Preferences changed concurrently; reload and try again")]
    Conflict,
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Unable to load or save account preferences")]
    Internal(#[from] anyhow::Error),
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Theme {
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Palette {
    Steel,
    Sky,
    Teal,
    Emerald,
    Amber,
    Coral,
    Rose,
    Iris,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Locale {
    #[serde(rename = "en-US")]
    English,
    #[serde(rename = "zh-CN")]
    Chinese,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum NumberScale {
    International,
    Chinese,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Background {
    Winter,
    None,
    Custom,
}

#[derive(Clone, Deserialize, Serialize)]
struct Custom {
    revision: String,
    name: String,
    position: i16,
    highlight: u8,
}

#[derive(Default, Deserialize, Serialize)]
struct Preferences {
    theme: Option<Theme>,
    palette: Option<Palette>,
    locale: Option<Locale>,
    number_scale: Option<NumberScale>,
    experimental: Option<bool>,
    background: Option<Background>,
    custom: Option<Custom>,
}

#[derive(Default, Deserialize, Serialize)]
struct Stored {
    preferences: Preferences,
    mime: Option<String>,
}

/// Lightweight response; null fields have not been configured by this account.
#[derive(Serialize)]
pub struct AccountPreferences {
    owner: String,
    #[serde(flatten)]
    preferences: Preferences,
}

/// A single standard base64 image and the metadata revision it belongs to.
#[derive(Serialize)]
pub struct AccountBackground {
    owner: String,
    revision: String,
    mime: String,
    data: String,
}

// Omitted patch fields are unchanged. Explicit null is allowed only for the two
// required fields of CustomChange, where it means absence or deletion.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Partial write bound to the owner returned by GET. Custom mutations require the
/// previous revision (null for creation) and a new value (null for deletion).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreferenceUpdate {
    owner: String,
    #[serde(default, deserialize_with = "present")]
    theme: Option<Theme>,
    #[serde(default, deserialize_with = "present")]
    palette: Option<Palette>,
    #[serde(default, deserialize_with = "present")]
    locale: Option<Locale>,
    #[serde(default, deserialize_with = "present")]
    number_scale: Option<NumberScale>,
    #[serde(default, deserialize_with = "present")]
    experimental: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    background: Option<Background>,
    #[serde(default, deserialize_with = "present")]
    custom: Option<CustomChange>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomChange {
    #[serde(deserialize_with = "Option::deserialize")]
    previous: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    value: Option<CustomValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CustomValue {
    #[serde(flatten)]
    metadata: Custom,
    #[serde(default, deserialize_with = "present")]
    image: Option<Image>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    mime: String,
    data: String,
}

impl Image {
    async fn validate(self) -> Result<Self, PreferenceError> {
        use PreferenceError::Invalid;
        if !matches!(
            self.mime.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        ) {
            return Err(Invalid("Expected a PNG, JPEG or WebP image"));
        }
        if self.data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err(Invalid("Background image exceeds 10 MiB"));
        }
        // Bound peak decoded memory even when several devices upload at once.
        static DECODE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let guard = DECODE.lock().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let bytes = STANDARD
                .decode(&self.data)
                .map_err(|_| Invalid("Invalid base64 image"))?;
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(Invalid("Background image exceeds 10 MiB"));
            }
            if !stravia_core::media::valid_raster_image(&bytes, &self.mime) {
                return Err(Invalid("Invalid or unsupported background image"));
            }
            Ok(self)
        })
        .await
        .context("background validation task failed")?
    }
}

impl Stored {
    fn parse(raw: Option<&str>) -> anyhow::Result<Self> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let stored: Self = serde_json::from_str(raw)?;
        anyhow::ensure!(
            stored.preferences.custom.is_some() == stored.mime.is_some()
                && (stored.preferences.background != Some(Background::Custom)
                    || stored.mime.is_some()),
            "inconsistent stored background metadata"
        );
        Ok(stored)
    }

    fn apply(&mut self, patch: &PreferenceUpdate) -> Result<(), PreferenceError> {
        use PreferenceError::{Conflict, Invalid};
        let prefs = &mut self.preferences;
        prefs.theme = patch.theme.or(prefs.theme);
        prefs.palette = patch.palette.or(prefs.palette);
        prefs.locale = patch.locale.or(prefs.locale);
        prefs.number_scale = patch.number_scale.or(prefs.number_scale);
        prefs.experimental = patch.experimental.or(prefs.experimental);
        prefs.background = patch.background.or(prefs.background);
        if let Some(change) = &patch.custom {
            if change.previous.as_ref() != prefs.custom.as_ref().map(|c| &c.revision) {
                return Err(Conflict);
            }
            if let Some(value) = &change.value {
                let meta = &value.metadata;
                if meta.revision.trim().is_empty()
                    || meta.revision.len() > 128
                    || Some(&meta.revision) == change.previous.as_ref()
                {
                    return Err(Invalid("Expected a new background revision"));
                }
                if meta.name.len() > 1024
                    || !(-100..=100).contains(&meta.position)
                    || meta.highlight > 100
                {
                    return Err(Invalid("Invalid background name, position or highlight"));
                }
                if let Some(image) = &value.image {
                    self.mime = Some(image.mime.clone());
                } else if self.mime.is_none() {
                    return Err(Invalid("A new background requires an image"));
                }
                prefs.custom = Some(meta.clone());
            } else {
                self.mime = None;
                prefs.custom = None;
                if prefs.background == Some(Background::Custom) && patch.background.is_none() {
                    prefs.background = Some(Background::None);
                }
            }
        }
        if prefs.background == Some(Background::Custom) && prefs.custom.is_none() {
            return Err(Invalid("Custom background is not configured"));
        }
        Ok(())
    }
}

fn key(principal: &AdminPrincipal) -> String {
    let digest = Sha256::digest(principal.user_id.as_bytes());
    format!("{KEY_PREFIX}{}", hex::encode(digest))
}

impl AdminService {
    /// GET account/preferences: read only this principal's metadata, never image data.
    /// Propagates storage errors and rejects unreadable persisted state.
    pub async fn account_preferences(
        &self,
        principal: &AdminPrincipal,
    ) -> Result<AccountPreferences, PreferenceError> {
        let raw = self.gw.storage.settings().get(&key(principal)).await?;
        Ok(AccountPreferences {
            owner: principal.user_id.clone(),
            preferences: Stored::parse(raw.as_deref())?.preferences,
        })
    }

    /// GET account/preferences/background: return None when no image is configured.
    /// A concurrent revision change is a conflict, never a mislabeled image.
    pub async fn account_background(
        &self,
        principal: &AdminPrincipal,
    ) -> Result<Option<AccountBackground>, PreferenceError> {
        let store = self.gw.storage.settings();
        let key = key(principal);
        let raw = store.get(&key).await?;
        let stored = Stored::parse(raw.as_deref())?;
        let Some(custom) = stored.preferences.custom else {
            return Ok(None);
        };
        let data = store.get(&format!("{key}:image")).await?;
        let now = store.get(&key).await?;
        if raw != now {
            let current = Stored::parse(now.as_deref())?.preferences.custom;
            if current.as_ref().map(|c| &c.revision) != Some(&custom.revision) {
                return Err(PreferenceError::Conflict);
            }
        }
        Ok(Some(AccountBackground {
            owner: principal.user_id.clone(),
            revision: custom.revision,
            mime: stored.mime.context("missing background MIME type")?,
            data: data.context("missing background image")?,
        }))
    }

    /// PUT account/preferences: merge only supplied fields and atomically commit the
    /// image change. Reject mismatched owners, stale revisions and invalid settings.
    pub async fn update_account_preferences(
        &self,
        principal: &AdminPrincipal,
        mut patch: PreferenceUpdate,
    ) -> Result<(), PreferenceError> {
        if patch.owner != principal.user_id {
            return Err(PreferenceError::Owner);
        }
        let store = self.gw.storage.settings();
        let key = key(principal);
        let mut raw = store.get(&key).await?;
        let mut stored = Stored::parse(raw.as_deref())?;
        stored.apply(&patch)?;
        if let Some(value) = patch.custom.as_mut().and_then(|c| c.value.as_mut())
            && let Some(image) = value.image.take()
        {
            value.image = Some(image.validate().await?);
        }
        let image_key = format!("{key}:image");
        let companion = patch
            .custom
            .as_ref()
            .and_then(|change| match &change.value {
                None => Some((image_key.as_str(), None)),
                Some(value) => value
                    .image
                    .as_ref()
                    .map(|image| (image_key.as_str(), Some(image.data.as_str()))),
            });
        // Rebase only on an actual CAS miss. Recheck the previous revision on every
        // rebase, including a simultaneous first upload on another server instance.
        for attempt in 0..4 {
            if attempt > 0 {
                raw = store.get(&key).await?;
                stored = Stored::parse(raw.as_deref())?;
                stored.apply(&patch)?;
            }
            let next = serde_json::to_string(&stored).context("serialize preferences")?;
            if store
                .compare_and_set(&key, raw.as_deref(), &next, companion)
                .await?
            {
                return Ok(());
            }
        }
        Err(PreferenceError::Conflict)
    }
}

#[cfg(test)]
mod tests;
