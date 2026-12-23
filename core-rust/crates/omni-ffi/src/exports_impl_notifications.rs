/// A command of the notifications (`omni_notifications_command`, docs/decisions/notifications.md).
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum NotificationCommandRequest {
    /// What was queued since the last take, ready to show.
    Take,
    GetSettings,
    SetSettings {
        settings: omni_app::NotificationSettings,
    },
    GetChat {
        dialog_key: String,
    },
    /// Mute for `minutes`; no `minutes` — until turned back on; `0` — turn back on.
    MuteChat {
        dialog_key: String,
        #[serde(default)]
        minutes: Option<u32>,
    },
    /// The chat's own message sound; none — the general one.
    SetChatSound {
        dialog_key: String,
        #[serde(default)]
        sound: Option<String>,
    },
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum NotificationCommandResponse {
    Notifications(Vec<omni_app::NotificationView>),
    Settings(omni_app::NotificationSettings),
    Chat(omni_app::ChatNotificationView),
}

fn notifications_command_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    to_result_payload((|| -> omni_types::OmniResult<NotificationCommandResponse> {
        let request: NotificationCommandRequest = parse_json_request(request_json, "notifications command")?;
        let app = &require_handle(handle)?.inner;
        Ok(match request {
            NotificationCommandRequest::Take => NotificationCommandResponse::Notifications(app.take_notifications()?),
            NotificationCommandRequest::GetSettings => NotificationCommandResponse::Settings(app.notification_settings()?),
            NotificationCommandRequest::SetSettings { settings } => {
                NotificationCommandResponse::Settings(app.set_notification_settings(&settings)?)
            }
            NotificationCommandRequest::GetChat { dialog_key } => NotificationCommandResponse::Chat(app.chat_notifications(&dialog_key)?),
            NotificationCommandRequest::MuteChat { dialog_key, minutes } => {
                NotificationCommandResponse::Chat(app.mute_chat(&dialog_key, minutes)?)
            }
            NotificationCommandRequest::SetChatSound { dialog_key, sound } => {
                NotificationCommandResponse::Chat(app.set_chat_sound(&dialog_key, sound)?)
            }
        })
    })())
}
