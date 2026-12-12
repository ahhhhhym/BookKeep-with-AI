pub mod appearance;
mod backup;
mod candidate_schema;
mod dataset;
mod db;
mod desktop;
pub mod envelope;
mod images;
mod ledger;
mod maintenance;
pub mod paths;
pub mod privacy;
mod probe;
mod provider_transport;
mod rate_limit;
mod recognition;
mod review;
pub mod router;
mod secrets;
mod startup;
mod tokens;

use appearance::ThemeSource;
use router::{dispatch_ipc_with_foreground, AppState};
use serde_json::Value;
use tauri::http::{Method, Request, Response, Uri};
use tauri::{
    DragDropEvent, Emitter, Manager, Theme, WebviewEvent, WebviewWindow, WebviewWindowBuilder, Window,
    WindowEvent,
};

fn is_foreground(window: &Window) -> bool {
    matches!(window.is_focused(), Ok(true))
        && matches!(window.is_visible(), Ok(true))
        && matches!(window.is_minimized(), Ok(false))
}

#[tauri::command]
async fn bookkeep_ipc(window: WebviewWindow, channel: String, request: Value) -> Value {
    if channel == "provider.probe"
        || channel.starts_with("image.")
        || channel.starts_with("recognition.")
        || channel.starts_with("candidate.")
        || channel.starts_with("dataset.")
        || channel == "window.openBillingDocs"
        || channel.starts_with("backup.")
        || matches!(channel.as_str(), "transaction.exportCsv" | "artifact.save")
    {
        let app = window.app_handle().clone();
        let label = window.label().to_owned();
        let request_id = envelope::extract_request_id(&request);
        return tauri::async_runtime::spawn_blocking(move || {
            let state = app.state::<AppState>();
            let response = router::dispatch_ipc(&state, &label, &channel, request);
            if channel == "backup.restore" && response["ok"] == true {
                if let Some(cancelled) = state.take_cancelled_close() {
                    let _ = app.emit("window/closeCancelled", cancelled);
                }
            }
            response
        })
        .await
        .unwrap_or_else(|_| {
            envelope::build_error_envelope(
                envelope::EnvelopeBase {
                    request_id,
                    data_epoch: None,
                    data_revision: 0,
                },
                envelope::AppError::unexpected().to_payload(),
            )
        });
    }
    let state = window.state::<AppState>();
    let foreground = if window.label() == "main"
        && matches!(
            channel.as_str(),
            "achievement.presentation" | "achievement.present"
        ) {
        state.sample_foreground(is_foreground(&window.as_ref().window()))
    } else {
        Default::default()
    };
    let allow_close = channel == "window.resolveClose" && request["payload"]["decision"] == "allow";
    let response =
        dispatch_ipc_with_foreground(&state, window.label(), &channel, request, foreground);
    if allow_close && response["ok"] == true && window.close().is_err() {
        if let Ok(mut close) = state.close.lock() {
            close.revoke_permit();
        }
    }
    if channel == "appearance.apply" && response["ok"] == true {
        let theme = match response["data"].as_str() {
            Some("light") => Some(Theme::Light),
            Some("dark") => Some(Theme::Dark),
            _ => None,
        };
        let _ = window.set_theme(theme);
    }
    response
}

pub fn is_allowed_navigation_url(url: &str, is_dev: bool) -> bool {
    const LOCAL_ORIGINS: [&str; 3] = [
        "tauri://localhost",
        "http://tauri.localhost",
        "https://tauri.localhost",
    ];
    LOCAL_ORIGINS
        .into_iter()
        .chain(is_dev.then_some("http://127.0.0.1:5273"))
        .any(|origin| {
            url.strip_prefix(origin)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['/', '?', '#']))
        })
}

fn preview_token<'a>(method: &Method, uri: &'a Uri) -> Option<&'a str> {
    if method != Method::GET || uri.query().is_some() {
        return None;
    }
    let authority = uri.authority()?.as_str();
    match uri.scheme_str() {
        Some("bookkeep") if authority == "localhost" => {}
        Some("http" | "https") if authority == "bookkeep.localhost" => {}
        _ => return None,
    }
    uri.path()
        .strip_prefix("/image/")
        .filter(|token| envelope::is_uuid_v4(token))
}

fn preview_response(
    state: &AppState,
    label: &str,
    request: &Request<Vec<u8>>,
) -> Response<Vec<u8>> {
    if label == "main" {
        if let Some(bytes) = preview_token(request.method(), request.uri())
            .and_then(|token| state.read_image_resource(token).ok())
        {
            return Response::builder()
                .status(200)
                .header("content-type", "image/png")
                .header("cache-control", "no-store")
                .header("x-content-type-options", "nosniff")
                .body(bytes)
                .expect("static headers");
        }
    }
    Response::builder()
        .status(404)
        .header("content-type", "text/plain")
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .body(b"Not Found".to_vec())
        .expect("static headers")
}

pub fn run() {
    let state = AppState::from_env();
    if state.layout.is_none() {
        eprintln!("STORAGE_UNAVAILABLE");
        std::process::exit(1);
    }

    let result = tauri::Builder::default()
        .manage(state)
        .register_uri_scheme_protocol("bookkeep", |context, request| {
            let state = context.app_handle().state::<AppState>();
            preview_response(&state, context.webview_label(), &request)
        })
        .on_webview_event(|webview, event| {
            if webview.label() == "main" {
                if let WebviewEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                    webview.state::<AppState>().authorize_image_drop(paths);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![bookkeep_ipc])
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    if let desktop::NativeClose::Prevent(request) = window.state::<AppState>().request_native_close() {
                        api.prevent_close();
                        if let Some(request) = request {
                            let _ = window.emit("window/closeRequested", request);
                        }
                    }
                    return;
                }
                let foreground = match event {
                    WindowEvent::Focused(false) | WindowEvent::Destroyed => false,
                    WindowEvent::Focused(true) | WindowEvent::Resized(_) => is_foreground(window),
                    _ => return,
                };
                window.state::<AppState>().sample_foreground(foreground);
            }
        })
        .setup(|app| {
            let state = app.state::<AppState>();
            // Supply the WebView2 profile path before creating the window.
            let layout = state.layout.as_ref().ok_or("STORAGE_UNAVAILABLE")?;
            let profile = layout.shell.join("webview2");
            std::fs::create_dir_all(&profile).map_err(|_| "STORAGE_UNAVAILABLE")?;
            let theme = match *state.appearance.lock().map_err(|_| "INTERNAL_ERROR")? {
                ThemeSource::System => None,
                ThemeSource::Light => Some(Theme::Light),
                ThemeSource::Dark => Some(Theme::Dark),
            };

            let window = WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?
                .data_directory(profile)
                .theme(theme)
                .on_navigation(|url| is_allowed_navigation_url(url.as_str(), tauri::is_dev()))
                .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                .build()?;
            #[cfg(windows)]
            {
                let owner = window.hwnd()?.0 as isize;
                state.desktop.lock().map_err(|_| "INTERNAL_ERROR")?.copy =
                    Box::new(move |text| desktop::copy_text(owner, text));
            }
            state.sample_foreground(is_foreground(&window.as_ref().window()));
            Ok(())
        })
        .run(tauri::generate_context!());
    if result.is_err() {
        eprintln!("INTERNAL_ERROR");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_protocol_requires_known_authority_get_and_a_bare_uuid() {
        let token = "2ba34832-a88d-487a-9f74-30a754ef6fd9";
        for origin in [
            "bookkeep://localhost",
            "http://bookkeep.localhost",
            "https://bookkeep.localhost",
        ] {
            let uri = format!("{origin}/image/{token}").parse().unwrap();
            assert_eq!(preview_token(&Method::GET, &uri), Some(token));
            assert!(preview_token(&Method::POST, &uri).is_none());
        }
        for url in [
            format!("http://example.invalid/image/{token}"),
            format!("bookkeep://localhost:1/image/{token}"),
            format!("bookkeep://localhost/image/{token}?x=1"),
            format!("bookkeep://localhost/image/{token}/extra"),
            "bookkeep://localhost/image/%2e%2e".to_owned(),
        ] {
            assert!(preview_token(&Method::GET, &url.parse().unwrap()).is_none());
        }
    }

    #[test]
    fn navigation_only_allows_local_origins() {
        for url in [
            "tauri://localhost",
            "tauri://localhost/index.html",
            "http://tauri.localhost/ledger",
            "https://tauri.localhost?view=ledger",
            "https://tauri.localhost#settings",
        ] {
            assert!(is_allowed_navigation_url(url, false), "{url}");
        }
        for url in ["http://127.0.0.1:5273", "http://127.0.0.1:5273/index.html"] {
            assert!(is_allowed_navigation_url(url, true), "{url}");
            assert!(!is_allowed_navigation_url(url, false), "{url}");
        }
        for url in [
            "https://example.com",
            "https://tauri.localhost.example.com",
            "https://tauri.localhost@evil.example",
            "https://evil.example@tauri.localhost",
            "https://tauri.localhost:1234",
            "tauri://localhost.evil/",
            "http://127.0.0.1:52730/",
            "http://127.0.0.1:5273@evil.example/",
            "file:///C:/index.html",
            "javascript:alert(1)",
            "data:text/plain,hello",
        ] {
            assert!(!is_allowed_navigation_url(url, true), "{url}");
        }
    }
}
