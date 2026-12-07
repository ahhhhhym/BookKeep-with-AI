pub mod appearance;
mod db;
pub mod envelope;
mod ledger;
pub mod paths;
pub mod privacy;
pub mod router;

use appearance::ThemeSource;
use router::{dispatch_ipc_with_foreground, AppState};
use serde_json::Value;
use tauri::{Manager, Theme, WebviewWindow, WebviewWindowBuilder, Window, WindowEvent};

fn is_foreground(window: &Window) -> bool {
    matches!(window.is_focused(), Ok(true))
        && matches!(window.is_visible(), Ok(true))
        && matches!(window.is_minimized(), Ok(false))
}

#[tauri::command]
fn bookkeep_ipc(
    window: WebviewWindow,
    state: tauri::State<'_, AppState>,
    channel: String,
    request: Value,
) -> Value {
    let foreground = if window.label() == "main"
        && matches!(
            channel.as_str(),
            "achievement.presentation" | "achievement.present"
        ) {
        state.sample_foreground(is_foreground(&window.as_ref().window()))
    } else {
        Default::default()
    };
    let response =
        dispatch_ipc_with_foreground(&state, window.label(), &channel, request, foreground);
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

pub fn run() {
    let state = AppState::from_env();
    if state.layout.is_none() {
        eprintln!("STORAGE_UNAVAILABLE");
        std::process::exit(1);
    }

    let result = tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![bookkeep_ipc])
        .on_window_event(|window, event| {
            if window.label() == "main" {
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
