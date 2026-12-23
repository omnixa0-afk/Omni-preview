package org.omni.android.core

import org.json.JSONArray
import org.json.JSONObject

enum class CallPhase { INCOMING, OUTGOING, ACTIVE, RECONNECTING }

/** Someone in a group call. [tag] names their streams. */
data class CallPerson(
    val pub: String, val tag: String, val me: Boolean, val muted: Boolean, val cameraOff: Boolean, val sharing: Boolean,
)

/** The call this profile is in, or the one that rings: 1:1, or a group's ([groupId]). */
data class Call(
    val id: String, val key: String, val name: String, val phase: CallPhase, val incoming: Boolean, val muted: Boolean,
    /** good · fair · poor · recovering. */
    val network: String?,
    val connectedAt: Long?,
    val groupId: String? = null,
    val people: List<CallPerson> = emptyList(),
    /** We control their computer, and this is no conversation: awaiting_owner · approved · refused. */
    val control: String? = null,
    /** Whose call it is: [key] may be of any of their devices. */
    val contactId: String? = null,
) {
    val rings get() = phase == CallPhase.INCOMING
}

/** A call going on in a group, ours or not. */
data class GroupCall(
    val groupId: String, val name: String, val id: String, val by: String, val startedAt: Long, val people: Int,
    val ringing: Boolean, val joined: Boolean,
)

/** [ended]: how the call that has just ended went, while the core still says it. */
data class CallNews(val call: Call?, val ended: String?, val groups: List<GroupCall>)

data class CallSounds(val on: Boolean, val incoming: String, val outgoing: String, val groupIncoming: String, val groupOutgoing: String)

private fun request(name: String, value: String) = JSONObject().put(name, value).bytes()

private const val FAILED = "Не удалось выполнить действие со звонком."

/** Null while the core is closed. */
suspend fun OmniCore.calls(): CallNews? = ifOpen { handle ->
    val inbox = NativeBridge.callInbox(handle).json() as JSONObject
    val groups = (NativeBridge.groupCalls(handle).json() as JSONArray).objects().map {
        GroupCall(
            it.getString("group_id"), coreText(it.getString("group_name")), it.getString("call_id"),
            coreText(it.optString("started_by_name")), it.getLong("started_at_unix_ms"), it.getInt("participant_count"),
            it.getBoolean("ringing"), it.getBoolean("joined"),
        )
    }
    val summary = inbox.optJSONObject("current_call")
        ?: inbox.optJSONArray("incoming_calls")?.objects()?.firstOrNull()
    // A phone is not controlled itself: a session where it would be the owner is not shown.
    val own = summary?.takeIf { it.optJSONObject("remote_control")?.getString("role") != "owner" }?.toCall()
    val call = own ?: groups.find { it.joined }?.let { joined ->
        NativeBridge.groupCall(handle, request("group_id", joined.groupId))?.json()?.let { it as? JSONObject }?.toGroupCall(joined)
    } ?: groups.find { it.ringing }?.let {
        Call(it.id, GROUP_PREFIX + it.groupId, it.name, CallPhase.INCOMING, true, false, null, null, it.groupId)
    }
    CallNews(call, summary?.optional("outcome"), groups)
}

private fun JSONObject.toCall(): Call? {
    val incoming = getString("direction") == "incoming"
    val connected = optLongOrNull("connected_at_unix_ms")
    val phase = when (getString("state")) {
        "active" -> CallPhase.ACTIVE
        // A call nobody answered slides here on its own; it is still waiting.
        "reconnecting" -> if (connected != null) CallPhase.RECONNECTING else CallPhase.OUTGOING
        "calling", "connecting" -> CallPhase.OUTGOING
        "ringing" -> if (incoming) CallPhase.INCOMING else CallPhase.OUTGOING
        else -> return null
    }
    val peer = getJSONArray("participants").objects().firstOrNull { !it.optBoolean("is_local") }
    return Call(
        getString("call_id"), getString("dialog_key"), peer?.optional("display_name") ?: tr("Собеседник"), phase, incoming,
        optBoolean("local_mic_muted"), optional("network_quality"), connected,
        control = optJSONObject("remote_control")?.getString("phase"), contactId = optional("contact_id"),
    )
}

private fun JSONObject.toGroupCall(notice: GroupCall): Call {
    val people = getJSONArray("members").objects().map {
        CallPerson(
            it.getString("member_pub"), it.getString("sender_tag_hex"), it.getBoolean("is_self"),
            it.getBoolean("is_muted"), it.getBoolean("is_camera_off"), it.getBoolean("is_screen_sharing"),
        )
    }
    return Call(
        getString("call_id"), getString("dialog_key"), notice.name, CallPhase.ACTIVE, false,
        people.find { it.me }?.muted == true, null, getLong("started_at_unix_ms"), notice.groupId, people,
    )
}

suspend fun OmniCore.placeCall(key: String) = runLong("Не удалось позвонить.") { handle ->
    if (key.startsWith(GROUP_PREFIX)) NativeBridge.startGroupCall(handle, request("group_id", key.removePrefix(GROUP_PREFIX))).done()
    else NativeBridge.placeCall(handle, request("dialog_key", key)).done()
}

suspend fun OmniCore.acceptCall(call: Call) = runLong("Не удалось ответить на звонок.") { handle ->
    if (call.groupId != null) NativeBridge.joinGroupCall(handle, request("group_id", call.groupId)).done()
    else NativeBridge.acceptCall(handle, request("call_id", call.id)).done()
}

/** Decline a call that rings, or leave the one we are in. */
suspend fun OmniCore.endCall(call: Call) = runLong(FAILED) { handle ->
    when {
        call.groupId != null && call.rings -> NativeBridge.dismissGroupCall(handle, request("group_id", call.groupId))
        call.groupId != null -> NativeBridge.leaveGroupCall(handle, request("group_id", call.groupId))
        call.rings -> NativeBridge.declineCall(handle, JSONObject().put("call_id", call.id).put("reason", "declined").bytes())
        else -> NativeBridge.hangUpCall(handle, request("call_id", call.id))
    }.done()
}

/** What the others see on our tile, or beside our name. */
suspend fun OmniCore.tellCallState(call: Call, muted: Boolean, camera: Boolean) = runLong(FAILED) { handle ->
    if (call.groupId != null) NativeBridge.groupCallState(handle, JSONObject().put("group_id", call.groupId)
        .put("muted", muted).put("camera_off", !camera).put("screen_sharing", false).bytes()).done()
    else NativeBridge.muteCall(handle, JSONObject().put("call_id", call.id).put("is_muted", muted).bytes()).done()
}

suspend fun OmniCore.callSounds(): CallSounds? = ifOpen { handle ->
    val settings = NativeBridge.notifications(handle, request("action", "get_settings")).json() as JSONObject
    CallSounds(
        settings.getBoolean("sounds"), settings.getString("incoming_call_sound"), settings.getString("outgoing_call_sound"),
        settings.getString("group_incoming_call_sound"), settings.getString("group_outgoing_call_sound"),
    )
}

suspend fun OmniCore.setCallSound(field: String, sound: String) = runLong("Не удалось изменить звук.") { handle ->
    val settings = NativeBridge.notifications(handle, request("action", "get_settings")).json() as JSONObject
    NativeBridge.notifications(handle, JSONObject().put("action", "set_settings")
        .put("settings", settings.put(field, sound)).bytes()).json()
}
