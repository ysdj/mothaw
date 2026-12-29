use super::*;

const INVALID: (&str, &str) = (
    "desktop_control_unavailable",
    "Desktop service control is unavailable",
);

pub async fn handle(
    State(app): State<Shared>,
    axum::extract::Path(operation): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    let action = match operation.as_str() {
        "restart" => 2,
        "stop" => 1,
        _ => return super::ipc_route_not_found(),
    };
    if app.admin.auth(&headers).is_none() {
        return super::ipc_unauthorized();
    };
    if app.desktop_control.is_none() {
        return super::ipc_error(
            StatusCode::NOT_IMPLEMENTED,
            "invalid",
            INVALID.0,
            INVALID.1,
            false,
        );
    }
    app.request_desktop_control(action);
    Json(json!({"protocol_version":1,"accepted":true,"action":operation})).into_response()
}
