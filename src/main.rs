mod immich;
mod render;

use std::{env, error::Error, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use headers::{ETag, HeaderMapExt, IfNoneMatch};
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
    let frame_key = api_key("FRAME_API_KEY")?;
    let listener = TcpListener::bind("0.0.0.0:8080").await?;
    let source = if let Some(immich) = Immich::from_env()? {
        let profiles = render::load_profiles()?;
        let seconds: u32 = match env::var_os("ROTATION_INTERVAL_SECS") {
            Some(_) => setting("ROTATION_INTERVAL_SECS")?
                .parse()
                .map_err(|_| "ROTATION_INTERVAL_SECS must be a positive integer")?,
            None => 900,
        };
        if seconds == 0 {
            return Err("ROTATION_INTERVAL_SECS must be a positive integer".into());
        }
        let (sender, current) = watch::channel(None);
        tokio::spawn(immich.rotate(Duration::from_secs(u64::from(seconds)), sender));
        Source::Album { current, profiles }
    } else {
        test_source()
    };
    let mode = match &source {
        Source::Test(_) => "test card",
        Source::Album { .. } => "Immich album",
    };
    eprintln!("Serving /frame.png on {} ({mode})", listener.local_addr()?);
    axum::serve(listener, app(frame_key, source)).await?;
    Ok(())
}

fn setting(name: &str) -> AppResult<String> {
    env::var(name).map_err(|error| format!("{name}: {error}").into())
}

fn api_key(name: &str) -> AppResult<HeaderValue> {
    let key = setting(name)?;
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(format!("{name} must be a non-empty ASCII key without whitespace").into());
    }
    let mut header = HeaderValue::from_str(&key)?;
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
        .with_state(Arc::new(App {
            api_key,
            source,
            slots: Arc::new(Semaphore::new(2)),
        }))
}

async fn serve_frame(State(app): State<Arc<App>>, uri: Uri, headers: HeaderMap) -> Response {
    let authorized = headers
        .get("x-api-key")
        .is_some_and(|key| bool::from(key.as_bytes().ct_eq(app.api_key.as_bytes())));
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, r#"ApiKey realm="frame""#)],
        )
            .into_response();
    }

    let condition = headers.typed_get::<IfNoneMatch>();
    match &app.source {
        Source::Test(etag) => {
            let png = (!unchanged(&condition, etag)).then(|| Bytes::from_static(TEST_IMAGE));
            frame_response(etag.clone(), png)
        }
        Source::Album { current, profiles } => {
            let options: RequestOptions =
                match serde_urlencoded::from_str(uri.query().unwrap_or_default()) {
                    Ok(options) => options,
                    Err(error) => {
                        return (
                            StatusCode::BAD_REQUEST,
                            format!("invalid frame options: {error}"),
                        )
                            .into_response();
                    }
                };
            let (settings, palette) = match options.resolve(profiles) {
                Ok(resolved) => resolved,
                Err(error) => return (StatusCode::BAD_REQUEST, error).into_response(),
            };
            let Some(photo) = current.borrow().clone() else {
                return (StatusCode::SERVICE_UNAVAILABLE, "no photo available").into_response();
            };
            let mut digest = Sha256::new();
            digest.update(RENDER_VERSION);
            digest.update(photo.digest);
            digest.update(
                serde_json::to_vec(&(settings, palette)).expect("validated settings serialize"),
            );
            let etag = format!("W/\"{:x}\"", digest.finalize())
                .parse()
                .expect("a quoted hex digest is a valid ETag");
            if unchanged(&condition, &etag) {
                return frame_response(etag, None);
            }

            let Ok(permit) = app.slots.clone().try_acquire_owned() else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                    "frame renderer is busy",
                )
                    .into_response();
            };
            let palette = palette.clone();
            match task::spawn_blocking(move || {
                let _permit = permit;
                render::png(&photo.pixels, settings, &palette)
            })
            .await
            {
                Ok(Ok(png)) => frame_response(etag, Some(Bytes::from(png))),
                error => {
                    eprintln!("Frame render failed: {error:?}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
    }
}

fn unchanged(condition: &Option<IfNoneMatch>, etag: &ETag) -> bool {
    condition
        .as_ref()
        .is_some_and(|condition| !condition.precondition_passes(etag))
}

fn frame_response(etag: ETag, png: Option<Bytes>) -> Response {
    let mut response = match png {
        Some(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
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
