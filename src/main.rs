use std::{env, error::Error};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use headers::{ETag, HeaderMapExt, IfNoneMatch};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

const TEST_IMAGE: &[u8] = include_bytes!("../assets/photopainter-test.png");

#[derive(Clone)]
struct Frame {
    api_key: HeaderValue,
    etag: ETag,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let api_key = env::var("FRAME_API_KEY")?;
    if api_key.is_empty() || !api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("FRAME_API_KEY must be a non-empty ASCII key without whitespace".into());
    }
    let app = app(HeaderValue::from_str(&api_key)?);
    let listener = TcpListener::bind("0.0.0.0:8080").await?;
    eprintln!("Serving /frame.png on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

fn app(api_key: HeaderValue) -> Router {
    let etag = format!("\"{:x}\"", Sha256::digest(TEST_IMAGE))
        .parse()
        .expect("a quoted hex digest is a valid ETag");
    Router::new()
        .route("/frame.png", get(serve_frame))
        .with_state(Frame { api_key, etag })
}

async fn serve_frame(State(frame): State<Frame>, headers: HeaderMap) -> Response {
    let authorized = headers
        .get("x-api-key")
        .is_some_and(|key| bool::from(key.as_bytes().ct_eq(frame.api_key.as_bytes())));
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, r#"ApiKey realm="frame""#)],
        )
            .into_response();
    }

    let unchanged = headers
        .typed_get::<IfNoneMatch>()
        .is_some_and(|condition| !condition.precondition_passes(&frame.etag));
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "image/png")], TEST_IMAGE).into_response()
    };
    response.headers_mut().typed_insert(frame.etag);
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
        let app = app(HeaderValue::from_static("test-key"));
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
