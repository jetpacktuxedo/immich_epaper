use std::{io::Cursor, sync::Arc, time::Duration};

use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage};
use reqwest::{Client, Response, Url, header::HeaderValue, redirect::Policy};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{sync::watch, task, time};
use uuid::Uuid;

use crate::{AppResult, Config, api_key};

const CANDIDATES: usize = 5;
const MAX_SEARCH_BYTES: usize = 512 * 1024;
const MAX_PREVIEW_BYTES: usize = 16 * 1024 * 1024;

pub struct Photo {
    id: Uuid,
    pub pixels: RgbImage,
    pub digest: [u8; 32],
}

pub struct Immich {
    client: Client,
    base: Url,
    album_id: Uuid,
    api_key: HeaderValue,
}

#[derive(Deserialize)]
struct Asset {
    id: Uuid,
    #[serde(rename = "type")]
    kind: String,
}

impl Immich {
    pub fn from_config(config: &Config) -> AppResult<Option<Self>> {
        let url = config.immich_url.as_deref();
        let album_id = config.immich_album_id.as_deref();
        let key = config.immich_api_key.as_deref();
        if (url, album_id, key) == (None, None, None) {
            return Ok(None);
        }

        let base = Url::parse(url.ok_or("IMMICH_URL is required")?)?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(
                "IMMICH_URL must be an HTTP(S) base URL without credentials, query, or fragment"
                    .into(),
            );
        }
        let album_id = album_id
            .ok_or("IMMICH_ALBUM_ID is required")?
            .parse()
            .map_err(|_| "IMMICH_ALBUM_ID must be a UUID")?;
        Ok(Some(Self {
            base,
            album_id,
            api_key: api_key("IMMICH_API_KEY", key.ok_or("IMMICH_API_KEY is required")?)?,
            client: Client::builder()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(8))
                .redirect(Policy::none())
                .build()?,
        }))
    }

    pub async fn rotate(self, interval: Duration, current: watch::Sender<Option<Arc<Photo>>>) {
        let mut ticks = time::interval(interval);
        ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let previous_id = current.borrow().as_ref().map(|photo| photo.id);
            match self.select(previous_id).await {
                Ok(photo) => {
                    current.send_replace(photo);
                }
                Err(error) => eprintln!("Immich rotation failed: {error}"),
            }
        }
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP(S) URLs have path segments")
            .pop_if_empty()
            .push("api")
            .extend(segments);
        url
    }

    async fn select(&self, previous_id: Option<Uuid>) -> AppResult<Option<Arc<Photo>>> {
        // This is the same album-scoped API used by the ESPHome Immich component.
        let search = self
            .client
            .post(self.url(&["search", "random"]))
            .header("x-api-key", self.api_key.clone())
            .json(&json!({
                "albumIds": [self.album_id], "type": "IMAGE", "size": CANDIDATES,
                "withExif": false, "withPeople": false
            }))
            .send()
            .await?;
        let assets: Vec<Asset> =
            serde_json::from_slice(&bounded_body(search, MAX_SEARCH_BYTES).await?)?;
        let mut candidates: Vec<_> = assets
            .into_iter()
            .filter(|asset| asset.kind == "IMAGE")
            .take(CANDIDATES)
            .collect();

        // Keep the random order, except that the current photo is the last choice.
        candidates.sort_by_key(|asset| Some(asset.id) == previous_id);
        let mut selection = Ok(None);
        for asset in candidates {
            match self.preview(asset.id).await {
                Ok(photo) => return Ok(Some(Arc::new(photo))),
                Err(error) => selection = Err(error),
            }
        }
        selection
    }

    async fn preview(&self, id: Uuid) -> AppResult<Photo> {
        let response = self
            .client
            .get(self.url(&["assets", &id.to_string(), "thumbnail"]))
            .header("x-api-key", self.api_key.clone())
            .query(&[("size", "preview")])
            .send()
            .await?;
        let bytes = bounded_body(response, MAX_PREVIEW_BYTES).await?;
        task::spawn_blocking(move || {
            let digest = Sha256::digest(&bytes).into();
            let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
            let mut limits = Limits::default();
            limits.max_image_width = Some(4096);
            limits.max_image_height = Some(4096);
            limits.max_alloc = Some(64 * 1024 * 1024);
            reader.limits(limits.clone());
            let mut decoder = reader.into_decoder()?;
            limits.reserve(decoder.total_bytes())?;
            decoder.set_limits(limits)?;
            let orientation = decoder.orientation()?;
            let mut image = DynamicImage::from_decoder(decoder)?;
            image.apply_orientation(orientation);
            Ok(Photo {
                id,
                digest,
                pixels: image.into_rgb8(),
            })
        })
        .await?
    }
}

async fn bounded_body(mut response: Response, limit: usize) -> AppResult<Vec<u8>> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "Immich returned HTTP {status} for {}",
            response.url().path()
        )
        .into());
    }
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(format!("Immich response exceeds {limit} bytes").into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - bytes.len() {
            return Err(format!("Immich response exceeds {limit} bytes").into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
