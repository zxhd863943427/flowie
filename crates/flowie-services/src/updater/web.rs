use std::sync::Arc;

use flowie_ui::platform::Os;
use futures::AsyncReadExt as _;
use http_client::http::Request;
use http_client::{AsyncBody, HttpClient};
use wasm_bindgen::JsCast as _;

use super::{parse_manifest_json, UpdateRelease};

pub async fn fetch_latest_release(
    http: Arc<dyn HttpClient>,
    running_version: String,
    include_prereleases: bool,
) -> Result<Option<UpdateRelease>, String> {
    let filename = if include_prereleases { "candidate.json" } else { "latest.json" };
    let origin = web_sys::window().and_then(|w| w.location().origin().ok()).unwrap_or_else(|| "https://flowie.org".to_string());
    let urls = [format!("{}/updates/{filename}", origin.trim_end_matches('/')), format!("https://media.flowie.org/updates/{filename}")];

    let mut last_err = String::new();
    for url in urls {
        let Ok(req) = Request::get(&url).header("Accept", "application/json").body(AsyncBody::empty()) else {
            continue;
        };
        match http.send(req).await {
            Ok(resp) if (200..300).contains(&resp.status().as_u16()) => {
                let mut bytes = Vec::new();
                if resp.into_body().read_to_end(&mut bytes).await.is_err() {
                    last_err = "failed to read update manifest".to_string();
                    continue;
                }
                let raw = String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 in update manifest: {e}"))?;
                return parse_manifest_json(&raw, &running_version, include_prereleases, Os::Web, false);
            }
            Ok(resp) => {
                last_err = format!("HTTP {}", resp.status());
            }
            Err(err) => {
                last_err = format!("{err}");
            }
        }
    }
    Err(format!("couldn't check for updates: {last_err}"))
}

pub fn apply_web_update() -> Result<(), String> {
    let win = web_sys::window().ok_or_else(|| "window is unavailable".to_string())?;
    if let Ok(func) = js_sys::Reflect::get(&win, &"__flowieApplyWebUpdate".into()) {
        if let Some(f) = func.dyn_ref::<js_sys::Function>() {
            let _ = f.call0(&win);
            return Ok(());
        }
    }
    win.location().reload().map_err(|e| format!("couldn't reload page: {e:?}"))
}
