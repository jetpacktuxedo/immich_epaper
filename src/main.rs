#[macro_use]
mod logger;
mod immich;
mod render;

use std::{env, error::Error, fs::File, io::ErrorKind, path::PathBuf, sync::Arc, time::Duration};
use chrono::Local;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use headers::{Authorization, ETag, HeaderMapExt, IfNoneMatch, authorization::Basic};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, watch},
    task,
};

use immich::{Immich, Photo};
use render::{Profiles, RequestOptions};

const TEST_IMAGE: &[u8] = include_bytes!("../assets/photopainter-test.png");
// Change this when the same photo, palette, and settings would render differently.
const RENDER_VERSION: &[u8] = b"epaper-v1";
type AppResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE", deny_unknown_fields)]
struct Config {
    frame_api_key: String,
    immich_url: Option<String>,
    immich_album_id: Option<String>,
    immich_api_key: Option<String>,
    rotation_interval_secs: Option<u32>,
    rotation_cron: Option<String>,
    panel_profiles_file: Option<PathBuf>,
}

impl Config {
    fn load() -> AppResult<Self> {
        let path = "secrets.json";
        match File::open(path) {
            Ok(file) => serde_json::from_reader(file).map_err(|error| {
                format!(
                    "{path}: invalid configuration at line {}, column {}",
                    error.line(),
                    error.column()
                )
                .into()
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self {
                frame_api_key: env_setting("FRAME_API_KEY")?.ok_or("FRAME_API_KEY is required")?,
                immich_url: env_setting("IMMICH_URL")?,
                immich_album_id: env_setting("IMMICH_ALBUM_ID")?,
                immich_api_key: env_setting("IMMICH_API_KEY")?,
                rotation_interval_secs: env_setting("ROTATION_INTERVAL_SECS")?
                    .map(|seconds| seconds.parse())
                    .transpose()
                    .map_err(|_| "ROTATION_INTERVAL_SECS must be a positive integer")?,
                rotation_cron: env_setting("ROTATION_CRON")?,
                panel_profiles_file: env::var_os("PANEL_PROFILES_FILE").map(PathBuf::from),
            }),
            Err(error) => Err(format!("{path}: {error}").into()),
        }
    }
}

enum Source {
    Test(ETag),
    Album {
        current: watch::Receiver<Option<Arc<Photo>>>,
        profiles: Profiles,
    },
}

struct App {
    api_key: HeaderValue,
    source: Source,
    slots: Arc<Semaphore>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> AppResult<()> {
    let config = Config::load()?;
    let frame_key = api_key("FRAME_API_KEY", &config.frame_api_key)?;
    let listener = TcpListener::bind("0.0.0.0:8080").await?;
    let source = if let Some(immich) = Immich::from_config(&config)? {
        let profiles = render::load_profiles(config.panel_profiles_file.as_deref())?;
        let (sender, current) = watch::channel(None);
        if let Some(cron_expr) = &config.rotation_cron {
            tokio::spawn(immich.run_cron_rotation(cron_expr.clone(), sender));
        } else {
            let seconds = config.rotation_interval_secs.unwrap_or(900);
            if seconds == 0 {
                return Err("ROTATION_INTERVAL_SECS must be a positive integer".into());
            }
            tokio::spawn(immich.rotate(Duration::from_secs(u64::from(seconds)), sender));
        }
        Source::Album { current, profiles }
    } else {
        test_source()
    };
    let mode = match &source {
        Source::Test(_) => "test card",
        Source::Album { .. } => "Immich album",
    };
    log_info!("Serving /frame.png on {} ({mode})", listener.local_addr()?);
    axum::serve(listener, app(frame_key, source)).await?;
    Ok(())
}

fn env_setting(name: &str) -> AppResult<Option<String>> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8").into()),
    }
}

fn api_key(name: &str, key: &str) -> AppResult<HeaderValue> {
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(format!("{name} must be a non-empty ASCII key without whitespace").into());
    }
    let mut header = HeaderValue::from_str(key)?;
    header.set_sensitive(true);
    Ok(header)
}

fn test_source() -> Source {
    Source::Test(
        format!("\"{:x}\"", Sha256::digest(TEST_IMAGE))
            .parse()
            .expect("a quoted hex digest is a valid ETag"),
    )
}

fn app(api_key: HeaderValue, source: Source) -> Router {
    Router::new()
        .route("/frame.png", get(serve_frame))
        .route("/compare.png", get(serve_compare))
        .route("/source", get(serve_source))
        .with_state(Arc::new(App {
            api_key,
            source,
            slots: Arc::new(Semaphore::new(2)),
        }))
}

async fn serve_frame(State(app): State<Arc<App>>, uri: Uri, headers: HeaderMap) -> Response {
    render_request(app, uri, headers, false).await
}

async fn serve_compare(State(app): State<Arc<App>>, uri: Uri, headers: HeaderMap) -> Response {
    render_request(app, uri, headers, true).await
}

async fn render_request(
    app: Arc<App>,
    uri: Uri,
    headers: HeaderMap,
    compare: bool,
) -> Response {
    if !matches_api_key(&headers, &app.api_key) {
        return unauthorized(r#"ApiKey realm="frame""#);
    }

    let condition = headers.typed_get::<IfNoneMatch>();
    match &app.source {
        Source::Test(etag) => {
            let png = (!unchanged(&condition, etag)).then(|| Bytes::from_static(TEST_IMAGE));
            image_response(etag.clone(), "image/png", png)
        }
        Source::Album { current, profiles } => {
            let query = uri.query().unwrap_or_default();
            let variants = if compare {
                render::RequestOptions::resolve_variants(query, profiles).map(|variants| {
                    variants
                        .into_iter()
                        .map(|(settings, palette)| (settings, palette.clone()))
                        .collect::<Vec<_>>()
                })
            } else {
                serde_urlencoded::from_str::<RequestOptions>(query)
                    .map_err(|error| format!("invalid frame options: {error}"))
                    .and_then(|options| {
                        options
                            .resolve(profiles)
                            .map(|(settings, palette)| vec![(settings, palette.clone())])
                            .map_err(str::to_owned)
                    })
            };
            let variants = match variants {
                Ok(variants) => variants,
                Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
            };
            let Some(photo) = current.borrow().clone() else {
                return (StatusCode::SERVICE_UNAVAILABLE, "no photo available").into_response();
            };
            let mut digest = Sha256::new();
            digest.update(RENDER_VERSION);
            digest.update(photo.digest);
            digest.update(
                serde_json::to_vec(&(compare, &variants)).expect("validated settings serialize"),
            );
            let etag = format!("W/\"{:x}\"", digest.finalize())
                .parse()
                .expect("a quoted hex digest is a valid ETag");
            if unchanged(&condition, &etag) {
                return image_response(etag, "image/png", None);
            }

            let Ok(permit) = app.slots.clone().try_acquire_owned() else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                    "frame renderer is busy",
                )
                    .into_response();
            };
            match task::spawn_blocking(move || {
                let _permit = permit;
                render::comparison(&photo.pixels, &variants)
            })
            .await
            {
                Ok(Ok(png)) => image_response(etag, "image/png", Some(Bytes::from(png))),
                error => {
                    log_err!("Frame render failed: {error:?}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
    }
}

async fn serve_source(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !matches_api_key(&headers, &app.api_key)
        && !headers
            .typed_get::<Authorization<Basic>>()
            .is_some_and(|auth| {
                auth.username() == "frame"
                    && bool::from(auth.password().as_bytes().ct_eq(app.api_key.as_bytes()))
            })
    {
        return unauthorized(r#"Basic realm="frame source""#);
    }

    let photo = match &app.source {
        Source::Album { current, .. } => current.borrow().clone(),
        Source::Test(_) => None,
    };
    let Some(photo) = photo else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no photo available").into_response();
    };

    let etag = format!("\"{:x}\"", photo.digest)
        .parse()
        .expect("a quoted hex digest is a valid ETag");
    let bytes = (!unchanged(&headers.typed_get(), &etag)).then(|| photo.preview.clone());
    image_response(etag, photo.content_type, bytes)
}

fn matches_api_key(headers: &HeaderMap, expected: &HeaderValue) -> bool {
    headers
        .get("x-api-key")
        .is_some_and(|key| bool::from(key.as_bytes().ct_eq(expected.as_bytes())))
}

fn unauthorized(challenge: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
}

fn unchanged(condition: &Option<IfNoneMatch>, etag: &ETag) -> bool {
    condition
        .as_ref()
        .is_some_and(|condition| !condition.precondition_passes(etag))
}

fn image_response(etag: ETag, content_type: &'static str, bytes: Option<Bytes>) -> Response {
    let mut response = match bytes {
        Some(bytes) => ([(header::CONTENT_TYPE, content_type)], bytes).into_response(),
        None => StatusCode::NOT_MODIFIED.into_response(),
    };
    response.headers_mut().typed_insert(etag);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    response
}

#[cfg(test)]
mod tests {
    use axum::{body, http::Request};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn secrets_file_supports_test_mode_with_just_a_frame_key() {
        let config: Config = serde_json::from_str(r#"{"FRAME_API_KEY":"test-key"}"#).unwrap();
        assert_eq!(config.frame_api_key, "test-key");
        assert!(Immich::from_config(&config).unwrap().is_none());
    }

    #[tokio::test]
    async fn frame_requires_a_key_even_when_the_etag_matches() {
        let app = app(HeaderValue::from_static("test-key"), test_source());
        let request = Request::get("/frame.png")
            .header("x-api-key", "test-key")
            .body(body::Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        let etag = response.headers()[header::ETAG].clone();
        let png = body::to_bytes(response.into_body(), TEST_IMAGE.len())
            .await
            .unwrap();
        assert_eq!(png.as_ref(), TEST_IMAGE);

        for (key, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some("wrong-key"), StatusCode::UNAUTHORIZED),
            (Some("test-key"), StatusCode::NOT_MODIFIED),
        ] {
            let mut request = Request::get("/frame.png").header(header::IF_NONE_MATCH, &etag);
            if let Some(key) = key {
                request = request.header("x-api-key", key);
            }
            let response = app
                .clone()
                .oneshot(request.body(body::Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            assert!(
                body::to_bytes(response.into_body(), 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
