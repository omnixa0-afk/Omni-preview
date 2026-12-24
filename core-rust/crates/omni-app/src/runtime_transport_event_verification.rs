// The local verification payload, and the bytes signed in answer to an older build's challenge.
// include!d into runtime_transport_events.rs - same module scope + imports.

/// What a contact compares with us: the safety number of our account — of its account id alone,
/// the same on every device of ours (docs/bugs/safety-number-differs-per-own-device.md) — and our
/// devices: this one and every other one of the account that is not revoked.
fn build_local_verification_payload(storage: &Storage) -> OmniResult<MyVerificationPayloadV1> {
    let local_account = storage
        .get_local_account()?
        .ok_or_else(|| OmniError::InvalidInput("local account is not available".to_string()))?;
    let local_device = storage
        .get_local_device()?
        .ok_or_else(|| OmniError::InvalidInput("local device is not available".to_string()))?;
    let account_id = local_account.descriptor.account_id.clone();
    let material = omni_identity::verification_material_for_identity_key(Some(&account_id.0));
    let descriptor = |device_id: &DeviceId, device_label: &str| DevicePublicDescriptorV1 {
        version: omni_protocol::PUBLIC_DESCRIPTOR_VERSION_V1,
        device_id: device_id.0.clone(),
        account_id: account_id.0.clone(),
        device_label: device_label.to_string(),
    };
    let mut devices = vec![descriptor(&local_device.device_id, &local_device.device_label)];
    for record in storage.list_account_devices(&account_id).unwrap_or_default() {
        if record.revoked_at_unix_ms.is_none() && record.chain.device.device_id != local_device.device_id {
            devices.push(descriptor(&record.chain.device.device_id, &record.device_label));
        }
    }

    Ok(MyVerificationPayloadV1 {
        version: omni_protocol::MY_VERIFICATION_PAYLOAD_VERSION_V1,
        account: AccountPublicDescriptorV1 {
            version: omni_protocol::PUBLIC_DESCRIPTOR_VERSION_V1,
            account_id: account_id.0.clone(),
            display_name: local_account.descriptor.display_name,
        },
        devices,
        fingerprint: material.fingerprint.ok_or_else(|| {
            OmniError::Internal("verification fingerprint was not derived".to_string())
        })?,
        safety_number: material.safety_number.ok_or_else(|| {
            OmniError::Internal("verification safety number was not derived".to_string())
        })?,
        exported_at_unix_ms: current_unix_ms(),
    })
}

fn verification_challenge_signing_bytes(
    challenge: &omni_types::VerificationChallengeV1,
) -> OmniResult<Vec<u8>> {
    #[derive(Serialize)]
    struct SigningPayload<'a> {
        version: u16,
        challenge_id: &'a str,
        nonce_hex: &'a str,
        issued_at_unix_ms: i64,
        expires_at_unix_ms: i64,
        remote_instance_id: Option<&'a str>,
        remote_account_id: Option<&'a str>,
    }

    serde_json::to_vec(&SigningPayload {
        version: challenge.version,
        challenge_id: &challenge.challenge_id,
        nonce_hex: &challenge.nonce_hex,
        issued_at_unix_ms: challenge.issued_at_unix_ms,
        expires_at_unix_ms: challenge.expires_at_unix_ms,
        remote_instance_id: challenge.remote_instance_id.as_deref(),
        remote_account_id: challenge.remote_account_id.as_deref(),
    })
    .map_err(|error| {
        OmniError::Internal(format!(
            "failed to serialize verification challenge: {error}"
        ))
    })
}

