use super::*;

fn protocol_error(error: AssetError) -> StatusCode {
    match error {
        AssetError::NotFound => StatusCode::NOT_FOUND,
        AssetError::Io => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::FORBIDDEN,
    }
}

fn empty_response(status: StatusCode) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header("content-length", "0")
        .body(Vec::new())
        .expect("static response headers are valid")
}

pub(super) fn normalize_asset_uri(uri: &str, scheme: &str) -> Option<String> {
    let internal_scheme = scheme.trim_end_matches("prot");
    if uri.starts_with(scheme) {
        return Some(uri.replacen(scheme, internal_scheme, 1));
    }
    let path = uri.strip_prefix(&format!("http://{scheme}.localhost/"))?;
    let (host, path) = path.split_once('/')?;
    Some(format!("{internal_scheme}://{host}/{path}"))
}

pub(super) fn protocol_origin_allowed(request: &Request<Vec<u8>>) -> bool {
    request
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok())
        .is_none_or(|origin| origin == MAIN_ORIGIN)
}

pub(super) fn serve_asset<R: tauri::Runtime>(
    context: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
    scheme: &'static str,
) -> Response<Vec<u8>> {
    if context.webview_label() != "main" || !protocol_origin_allowed(&request) {
        return empty_response(StatusCode::FORBIDDEN);
    }
    let Some(raw) = normalize_asset_uri(&request.uri().to_string(), scheme) else {
        return empty_response(StatusCode::FORBIDDEN);
    };
    let state = context.app_handle().state::<state::AppState>();
    let plan = match state.assets.resolve(&raw) {
        Ok(plan) => plan,
        Err(error) => return empty_response(protocol_error(error)),
    };
    let range_header = request.headers().get("range").and_then(|v| v.to_str().ok());
    let response_headers = match headers(&plan, range_header) {
        Ok(value) => value,
        Err(error) => return empty_response(protocol_error(error)),
    };
    if response_headers.status == 416 {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header("content-length", "0")
            .header(
                "content-range",
                response_headers.content_range.unwrap_or_default(),
            )
            .body(Vec::new())
            .expect("static response headers are valid");
    }
    let file = match state.assets.open(&plan) {
        Ok(file) => file,
        Err(error) => return empty_response(protocol_error(error)),
    };
    let range = match plan_range(range_header, plan.length) {
        Ok(range @ (Range::Full | Range::Partial { .. })) => range,
        _ => return empty_response(StatusCode::RANGE_NOT_SATISFIABLE),
    };
    let mut body = match Body::new(file, range, plan.length) {
        Ok(body) => body,
        Err(error) => return empty_response(protocol_error(error)),
    };
    let mut bytes = Vec::new();
    if body
        .by_ref()
        .take(response_headers.content_length)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(response_headers.status).unwrap_or(StatusCode::OK))
        .header("content-type", response_headers.content_type)
        .header("content-length", response_headers.content_length)
        .header("accept-ranges", response_headers.accept_ranges)
        .header("access-control-allow-origin", MAIN_ORIGIN);
    if let Some(value) = response_headers.content_range {
        builder = builder.header("content-range", value);
    }
    builder
        .body(bytes)
        .expect("static response headers are valid")
}
