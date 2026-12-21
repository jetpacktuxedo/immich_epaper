use std::{io::Cursor, sync::Arc, time::Duration};
 
use axum::body::Bytes;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage};
use reqwest::{Client, Response, Url, header::HeaderValue, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256, digest::Output};
use tokio::{sync::watch, task, time};
use uuid::Uuid;
use chrono::Local;
use cron::Schedule;
use std::str::FromStr;
 
use crate::{AppResult, Config, api_key};

const CANDIDATES: usize = 5;
const MAX_SEARCH_BYTES: usize = 512 * 1024;
const MAX_PREVIEW_BYTES: usize = 16 * 1024 * 1024;

pub struct Photo {
    id: Uuid,
    pub pixels: RgbImage,
    pub digest: Output<Sha256>,
    pub preview: Bytes,
    pub content_type: &'static str,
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

#[derive(Deserialize)]
struct ServerVersion {
    major: u32,
    minor: u32,
}

fn random_search(album_id: Uuid, version: Option<ServerVersion>) -> Value {
    let mut body = json!({ "size": CANDIDATES, "withExif": false, "withPeople": false });
    // Older Immich versions may silently discard the structured filter.
    if version.is_some_and(|version| (version.major, version.minor) >= (3, 2)) {
        body["filter"] = json!({ "albumIds": { "any": [album_id] }, "type": { "eq": "IMAGE" } });
    } else {
        body["albumIds"] = json!([album_id]);
        body["type"] = json!("IMAGE");
    }
    body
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
            let _ = self.perform_rotation(current).await;
        }
    }

    pub async fn run_cron_rotation(self, cron_expr: String, current: watch::Sender<Option<Arc<Photo>>>) {
        let schedule = match Schedule::from_str(cron_expr) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Invalid cron expression {cron_expr}: {e}");
                return;
            }
        };

        // Pull an initial image immediately on startup
        let _ = self.perform_rotation(current).await;

        loop {
            let now = Local::now();
            let mut next_tick = None;
            
            for tick in schedule.iter(now) {
                if tick > now {
                    next_tick = Some(tick);
                    break;
                }
            }

            if let Some(tick) = next_tick {
                let duration = tick.signed_duration_since(now).to_std().unwrap_or(Duration::from_secs(0));
                if duration.as_secs() == 0 {
                    // If the tick is now, we should wait a bit to avoid immediate re-triggering
                    // or just sleep for a very short time.
                    time::sleep(Duration::from_millis(1000)).await;
                } else {
                    time::sleep(duration).await;
                }
            } else {
                // This should not happen with a valid cron expression and a future tick
                time::sleep(Duration::from_secs(60)).await;
            }

            let _ = self.perform_rotation(current).await;
        }
    }

    async fn perform_rotation(&self, current: watch::Sender<Option<Arc<Photo>>>) -> AppResult<()> {
        let previous_id = current.borrow().as_ref().map(|photo| photo.id);
        match self.select(previous_id).await {
            Ok(photo) => {
                if photo.is_none() {
                    eprintln!(
                        "Immich search returned no still images for the configured album"
                    );
                }
                current.send_replace(photo);
            }
            Err(error) => eprintln!("Immich rotation failed: {error}"),
        }
        Ok(())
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

    async fn server_version(&self) -> AppResult<ServerVersion> {
        let response = self
            .client
            .get(self.url(&["server", "version"]))
            .send()
            .await?;
        Ok(serde_json::from_slice(
            &bounded_body(response, 4096).await?,
        )?)
    }

    async fn select(&self, previous_id: Option<Uuid>) -> AppResult<Option<Arc<Photo>>> {
        let version = self.server_version().await.ok();
        let search = self
            .client
            .post(self.url(&["search", "random"]))
            .header("x-api-key", self.api_key.clone())
            .json(&random_search(self.album_id, version))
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
        let preview = Bytes::from(bounded_body(response, MAX_PREVIEW_BYTES).await?);
        task::spawn_blocking(move || {
            let digest = Sha256::digest(&preview);
            let mut reader =
                ImageReader::new(Cursor::new(preview.clone())).with_guessed_format()?;
            let content_type = reader
                .format()
                .ok_or("unknown preview image format")?
                .to_mime_type();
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
                preview,
                content_type,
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

#[cfg(test)]
mod tests {
    use axum::{
        body,
        http::{Request, StatusCode, header},
    };
    use headers::{Authorization, HeaderMapExt};
    use tower::ServiceExt;

    use super::*;
    use crate::{Source, TEST_IMAGE, app, render};

    #[test]
    fn random_search_filters_the_album_on_both_api_versions() {
        let album_id = "10000000-0000-4000-8000-000000000001".parse().unwrap();
        let modern = random_search(album_id, Some(ServerVersion { major: 3, minor: 2 }));
        assert_eq!(
            modern["filter"],
            json!({ "albumIds": { "any": [album_id] }, "type": { "eq": "IMAGE" } })
        );
        assert!(modern.get("albumIds").is_none());

        for version in [Some(ServerVersion { major: 3, minor: 1 }), None] {
            let legacy = random_search(album_id, version);
            assert_eq!(legacy["albumIds"], json!([album_id]));
            assert_eq!(legacy["type"], "IMAGE");
            assert!(legacy.get("filter").is_none());
        }
    }

    #[tokio::test]
    async fn source_serves_the_selected_preview_without_rendering() {
        let preview = Bytes::from_static(TEST_IMAGE);
        let photo = Photo {
            id: Uuid::nil(),
            pixels: RgbImage::new(1, 1),
            digest: Sha256::digest(&preview),
            preview,
            content_type: "image/png",
        };
        let (_sender, current) = watch::channel(Some(Arc::new(photo)));
        let app = app(
            HeaderValue::from_static("test-key"),
            Source::Album {
                current,
                profiles: render::load_profiles(None).unwrap(),
            },
        );

        let mut request = Request::get("/source?refresh=1")
            .body(body::Body::empty())
            .unwrap();
        let unauthorized = app
            .clone()
            .oneshot(Request::get("/source").body(body::Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        request
            .headers_mut()
            .typed_insert(Authorization::basic("frame", "test-key"));
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        let bytes = body::to_bytes(response.into_body(), TEST_IMAGE.len())
            .await
            .unwrap();
        assert_eq!(bytes.as_ref(), TEST_IMAGE);
    }
}
