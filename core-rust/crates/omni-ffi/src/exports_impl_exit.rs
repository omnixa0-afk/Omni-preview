/// A command of the «Прокси» section (`omni_exit_command`).
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ExitCommandRequest {
    SetGrant {
        account_id: omni_identity::AccountId,
        device_id: omni_identity::DeviceId,
        #[serde(default)]
        mode: Option<omni_types::ExitGrantMode>,
    },
    SetSettings {
        settings: omni_storage::ExitSettings,
    },
    AnswerAsk {
        session_id_hex: String,
        accept: bool,
    },
    EndSession {
        session_id_hex: String,
    },
    Connect {
        account_id: omni_identity::AccountId,
        device_id: omni_identity::DeviceId,
    },
    Disconnect,
    SetSystemProxy {
        on: bool,
    },
    SetCouriersViaExit {
        on: bool,
    },
    /// This device's local proxy rules (the default list until saved).
    GetRules,
    /// Save the whole list; a bad list answers with every refused place in `errors`, nothing saved.
    SetRules {
        rules: omni_app::ProxyRules,
    },
    /// «Проверить назначение»: `host`, `host:port` or `ip` → the rule that decides and its action,
    /// for TCP or UDP and, if given, a program.
    CheckDestination {
        target: String,
        #[serde(default)]
        network: omni_app::ProxyNetwork,
        #[serde(default)]
        program: Option<String>,
    },
    /// Turn the proxy on or off (Settings → «Для опытных»).
    SetEnabled {
        on: bool,
    },
    /// The geo lists the saved rules name, and whether each is here.
    GetLists,
    /// Fetch every list the saved rules name again now.
    RefreshLists,
    /// The destinations the local proxy decided lately (the editor's suggestions).
    GetRecent,
}

/// The section's commands answer with the snapshot; the rules commands with the list or the check.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum ExitCommandResponse {
    Snapshot(omni_app::ExitSnapshot),
    Rules(omni_app::ProxyRules),
    Check(omni_app::ProxyDestinationCheck),
    Lists(Vec<omni_app::GeoListView>),
    Recent(Vec<omni_app::RecentDestination>),
}

/// A refused command: the rules' places (structured, inside the error envelope) or any other error.
enum ExitCommandError {
    Rules(Vec<omni_app::ProxyRuleError>),
    Other(omni_types::OmniError),
}

impl From<omni_types::OmniError> for ExitCommandError {
    fn from(error: omni_types::OmniError) -> Self {
        Self::Other(error)
    }
}

fn exit_get_snapshot_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).and_then(|handle| handle.inner.exit_snapshot()))
}

fn exit_get_asks_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).map(|handle| handle.inner.exit_asks()))
}

fn exit_command_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let outcome = (|| -> Result<ExitCommandResponse, ExitCommandError> {
        let request: ExitCommandRequest = parse_json_request(request_json, "exit command")?;
        let app = &require_handle(handle)?.inner;
        Ok(match request {
            ExitCommandRequest::SetGrant { account_id, device_id, mode } => {
                ExitCommandResponse::Snapshot(app.set_exit_grant(&account_id, &device_id, mode)?)
            }
            ExitCommandRequest::SetSettings { settings } => ExitCommandResponse::Snapshot(app.set_exit_settings(settings)?),
            ExitCommandRequest::AnswerAsk { session_id_hex, accept } => {
                ExitCommandResponse::Snapshot(app.answer_exit_ask(&session_id_hex, accept)?)
            }
            ExitCommandRequest::EndSession { session_id_hex } => ExitCommandResponse::Snapshot(app.end_exit_session(&session_id_hex)?),
            ExitCommandRequest::Connect { account_id, device_id } => {
                ExitCommandResponse::Snapshot(app.connect_exit(&account_id, &device_id)?)
            }
            ExitCommandRequest::Disconnect => ExitCommandResponse::Snapshot(app.disconnect_exit()?),
            ExitCommandRequest::SetSystemProxy { on } => ExitCommandResponse::Snapshot(app.set_system_proxy(on)?),
            ExitCommandRequest::SetCouriersViaExit { on } => ExitCommandResponse::Snapshot(app.set_couriers_via_exit(on)?),
            ExitCommandRequest::GetRules => ExitCommandResponse::Rules(app.proxy_rules()?),
            ExitCommandRequest::SetRules { rules } => {
                let errors = omni_app::validate_proxy_rules(&rules);
                if !errors.is_empty() {
                    return Err(ExitCommandError::Rules(errors));
                }
                ExitCommandResponse::Rules(app.set_proxy_rules(rules)?)
            }
            ExitCommandRequest::CheckDestination { target, network, program } => {
                ExitCommandResponse::Check(app.check_proxy_destination(&target, network, program.as_deref())?)
            }
            ExitCommandRequest::SetEnabled { on } => ExitCommandResponse::Snapshot(app.set_proxy_enabled(on)?),
            ExitCommandRequest::GetLists => ExitCommandResponse::Lists(app.proxy_lists()?),
            ExitCommandRequest::RefreshLists => ExitCommandResponse::Lists(app.refresh_proxy_lists()?),
            ExitCommandRequest::GetRecent => ExitCommandResponse::Recent(app.proxy_recent()),
        })
    })();
    match outcome {
        Ok(response) => to_c_string_payload(&response),
        Err(ExitCommandError::Rules(errors)) => to_c_string_payload(&serde_json::json!({
            "ok": false,
            "error": { "kind": "invalid_input", "message": "the proxy rules have errors" },
            "errors": errors,
        })),
        Err(ExitCommandError::Other(error)) => to_c_string_payload(&ErrorEnvelope { ok: false, error }),
    }
}
