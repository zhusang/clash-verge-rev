use super::handle::Handle;
use crate::{APP_HANDLE, utils::window_manager::WindowManager};
use clash_verge_logging::{Type, logging};
use serde_json::json;
use smartstring::alias::String;

use tauri::Emitter as _;

#[derive(Debug)]
pub enum FrontendEvent<'a> {
    RefreshClash,
    RefreshProxy,
    RefreshVerge,
    NoticeMessage { status: &'a str, message: String },
    ProfileChanged { current_profile_id: &'a String },
    TimerUpdated { profile_index: &'a String },
    ProfileUpdateStarted { uid: &'a String },
    ProfileUpdateCompleted { uid: &'a String },
}

#[derive(Debug)]
pub struct NotificationSystem {}

impl NotificationSystem {
    fn serialize_event(event: FrontendEvent) -> (&'static str, Result<serde_json::Value, serde_json::Error>) {
        match event {
            FrontendEvent::RefreshClash => ("verge://refresh-clash-config", Ok(json!("yes"))),
            FrontendEvent::RefreshProxy => ("verge://refresh-proxy-config", Ok(serde_json::Value::Null)),
            FrontendEvent::RefreshVerge => ("verge://refresh-verge-config", Ok(json!("yes"))),
            FrontendEvent::NoticeMessage { status, message } => {
                ("verge://notice-message", serde_json::to_value((status, message)))
            }
            FrontendEvent::ProfileChanged { current_profile_id } => ("profile-changed", Ok(json!(current_profile_id))),
            FrontendEvent::TimerUpdated { profile_index } => ("verge://timer-updated", Ok(json!(profile_index))),
            FrontendEvent::ProfileUpdateStarted { uid } => ("profile-update-started", Ok(json!({ "uid": uid }))),
            FrontendEvent::ProfileUpdateCompleted { uid } => ("profile-update-completed", Ok(json!({ "uid": uid }))),
        }
    }

    pub(crate) fn send_event(event: FrontendEvent) {
        let Some(app) = APP_HANDLE.get() else {
            return;
        };
        let (name, Ok(payload)) = Self::serialize_event(event) else {
            return;
        };

        // Tauri holds the webview registry lock during emit. With tracing enabled,
        // eval waits for the UI thread, which may itself need that lock for IPC.
        // Queue both lookup and delivery, without retaining a window across teardown.
        if let Err(err) = app.run_on_main_thread(move || {
            if Handle::global().is_exiting() {
                return;
            }
            if let Some(window) = WindowManager::get_main_window()
                && let Err(err) = window.emit(name, payload)
            {
                logging!(warn, Type::Frontend, "Event emit failed ({name}): {err}");
            }
        }) {
            logging!(warn, Type::Frontend, "Event dispatch failed ({name}): {err}");
        }
    }
}

#[cfg(all(test, windows, feature = "custom-protocol", not(feature = "clippy")))]
mod windows_tests;
