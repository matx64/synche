use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use rust_embed::{EmbeddedFile, RustEmbed};

#[derive(RustEmbed)]
#[folder = "../gui/static"]
struct StaticAssets;

pub(crate) async fn static_handler(uri: Uri, headers: HeaderMap) -> Response {
    let Some(path) = uri.path().strip_prefix("/static/") else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    let Some(path) = sanitize_asset_path(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Some(file) = StaticAssets::get(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let etag = sha256_etag(&file);
    let etag_value =
        HeaderValue::from_str(&etag).expect("a quoted hex digest is always a valid header value");
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        && if_none_match_matches(inm, &etag)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        response.headers_mut().insert(header::ETAG, etag_value);
        return response;
    }

    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut response = (StatusCode::OK, file.data.into_owned()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.essence_str())
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(header::ETAG, etag_value);
    response
}

fn sha256_etag(file: &EmbeddedFile) -> String {
    let hex: String = file
        .metadata
        .sha256_hash()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("\"{hex}\"")
}

fn if_none_match_matches(value: &str, etag: &str) -> bool {
    value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
    })
}

fn sanitize_asset_path(path: &str) -> Option<&str> {
    let path = path.strip_prefix('/').unwrap_or(path);

    if path.is_empty()
        || path.contains('\\')
        || path.contains('\0')
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }

    Some(path)
}
