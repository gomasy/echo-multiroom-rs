use axum::{
    Router,
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use tower_http::services::ServeDir;

/// A content-hashed name is never reused, so its bytes can be held forever.
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// For names that survive a deploy. ServeDir answers with a 304 from its ETag,
/// and `public` lets a CDN store the bytes.
const REVALIDATE: &str = "public, max-age=0, must-revalidate";

/// The app shell and the message catalogs. A router of its own, so the layer
/// cannot reach /api.
pub fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    router_for("front/dist")
}

fn router_for<S: Clone + Send + Sync + 'static>(dist: &str) -> Router<S> {
    Router::new()
        .nest_service("/locales", ServeDir::new("front/locales"))
        .fallback_service(ServeDir::new(dist))
        .layer(middleware::from_fn(set_cache_control))
}

async fn set_cache_control(request: Request, next: Next) -> Response {
    let value = cache_control_for(request.uri().path());
    let mut response = next.run(request).await;

    // A 404 under a hashed name must not outlive the deploy that publishes the
    // file.
    if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    }

    response
}

fn cache_control_for(path: &str) -> &'static str {
    if is_content_hashed(path) {
        IMMUTABLE
    } else {
        REVALIDATE
    }
}

/// Whether the path names a content-hashed bundle (see
/// front/parcel-plugins/namer.cjs).
fn is_content_hashed(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    let Some((stem, _extension)) = name.rsplit_once('.') else {
        return false;
    };
    let Some((_, hash)) = stem.rsplit_once('.') else {
        return false;
    };
    // Parcel writes eight; fewer could be a merely dotted name
    // (`vendor.min.js`).
    hash.len() >= 8 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Uri;
    use tower::ServiceExt;

    async fn get(router: Router<()>, path: &'static str) -> Response {
        let mut request = Request::new(Body::empty());
        *request.uri_mut() = Uri::from_static(path);
        let Ok(response) = router.oneshot(request).await;
        response
    }

    fn cache_control(response: &Response) -> Option<&str> {
        response.headers().get(header::CACHE_CONTROL)?.to_str().ok()
    }

    #[test]
    fn only_hashed_bundles_are_immutable() {
        for path in ["/front.ade1b22c.js", "/logo.e60bc5d3.svg"] {
            assert_eq!(cache_control_for(path), IMMUTABLE, "{path}");
        }
        for path in [
            "/",
            "/index.html",
            "/locales/ja.json",
            "/icon-192.png",
            "/vendor.min.js",
            "/front.1234567.js",
            "/app.zzzzzzzz.js",
            "/app.4F3A2B1C.js",
            "/4f3a2b1c/index.html",
            "/4f3a2b1c.js",
        ] {
            assert_eq!(cache_control_for(path), REVALIDATE, "{path}");
        }
    }

    #[tokio::test]
    async fn a_served_catalog_carries_the_header() {
        let response = get(router(), "/locales/ja.json").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(cache_control(&response), Some(REVALIDATE));
    }

    #[tokio::test]
    async fn a_miss_is_left_uncacheable() {
        let response = get(router(), "/index.4f3a2b1c.js").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(cache_control(&response), None);
    }
}
