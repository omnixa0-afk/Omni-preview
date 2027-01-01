#include <android/native_window_jni.h>
#include <dlfcn.h>
#include <jni.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef struct OmniAppHandle OmniAppHandle;
extern char *omni_configure_platform_secret_wrap_key_hex(const char *);
extern OmniAppHandle *omni_app_init(const char *);
extern void omni_app_free(OmniAppHandle *);
extern void omni_string_free(char *);

#define JNI(name) Java_org_omni_android_core_NativeBridge_##name

static void wipe(void *buffer, size_t length) {
    volatile unsigned char *p = buffer;
    while (length--) *p++ = 0;
}

static void fail(JNIEnv *env) {
    jclass type = (*env)->FindClass(env, "java/lang/IllegalStateException");
    if (type) (*env)->ThrowNew(env, type, "Omni native bridge failure");
}

// The Rust ABI expects standard UTF-8. JNI's modified UTF-8 is incompatible
// with supplementary characters, so only byte arrays cross the boundary.
static char *argument(JNIEnv *env, jbyteArray bytes) {
    if (!bytes) {
        fail(env);
        return NULL;
    }
    jsize size = (*env)->GetArrayLength(env, bytes);
    char *text = malloc((size_t)size + 1);
    if (!text) {
        fail(env);
        return NULL;
    }
    (*env)->GetByteArrayRegion(env, bytes, 0, size, (jbyte *)text);
    if ((*env)->ExceptionCheck(env)) {
        free(text);
        return NULL;
    }
    if (memchr(text, 0, size)) {
        free(text);
        fail(env);
        return NULL;
    }
    text[size] = 0;
    return text;
}

static jbyteArray result(JNIEnv *env, char *text) {
    if (!text) return NULL;
    size_t size = strlen(text);
    jbyteArray bytes = NULL;
    if (size <= INT32_MAX) {
        bytes = (*env)->NewByteArray(env, (jsize)size);
        if (bytes) (*env)->SetByteArrayRegion(env, bytes, 0, (jsize)size, (jbyte *)text);
    } else {
        fail(env);
    }
    // CString::from_raw needs the original length, so preserve its NUL position
    // while scrubbing response data (including the initial recovery phrase).
    memset(text, ' ', size);
    omni_string_free(text);
    return bytes;
}

extern char *omni_android_courier_token(void);
extern int32_t omni_android_courier_start(const char *);
extern void omni_android_courier_port(int32_t);

JNIEXPORT jbyteArray JNICALL JNI(courierToken)(JNIEnv *env, jobject self) {
    (void)self;
    return result(env, omni_android_courier_token());
}

JNIEXPORT jint JNICALL JNI(startCourier)(JNIEnv *env, jobject self, jbyteArray token) {
    (void)self;
    char *text = argument(env, token);
    if (!text) return 0;
    int32_t port = omni_android_courier_start(text);
    wipe(text, strlen(text));
    free(text);
    return port;
}

JNIEXPORT void JNICALL JNI(courierPort)(JNIEnv *env, jobject self, jint port) {
    (void)env;
    (void)self;
    omni_android_courier_port(port);
}

JNIEXPORT jlong JNICALL JNI(open)(JNIEnv *env, jobject self, jbyteArray key, jbyteArray config) {
    (void)self;
    if (!key || (*env)->GetArrayLength(env, key) != 32) return 0;
    unsigned char raw[32];
    (*env)->GetByteArrayRegion(env, key, 0, 32, (jbyte *)raw);
    if ((*env)->ExceptionCheck(env)) {
        wipe(raw, sizeof raw);
        return 0;
    }
    const char digits[] = "0123456789abcdef";
    char hex[65] = {0};
    for (int i = 0; i < 32; ++i) {
        hex[2*i] = digits[raw[i] >> 4];
        hex[2*i+1] = digits[raw[i] & 15];
    }
    wipe(raw, sizeof raw);
    char *error = omni_configure_platform_secret_wrap_key_hex(hex);
    wipe(hex, sizeof hex);
    if (error) {
        omni_string_free(error);
        return 0;
    }
    char *text = argument(env, config);
    if (!text) return 0;
    OmniAppHandle *app = omni_app_init(text);
    free(text);
    return (jlong)(intptr_t)app;
}

JNIEXPORT void JNICALL JNI(close)(JNIEnv *env, jobject self, jlong handle) {
    (void)env;
    (void)self;
    omni_app_free((OmniAppHandle *)(intptr_t)handle);
}

// New releases: no profile takes part, so no handle.
extern char *omni_update_check(const char *);
extern char *omni_update_fetch(const char *);
extern uint64_t omni_update_progress(void);
extern void omni_update_stop(void);

static jbyteArray update_request(JNIEnv *env, jbyteArray bytes, char *(*symbol)(const char *)) {
    char *input = argument(env, bytes);
    if (!input) return NULL;
    char *output = symbol(input);
    free(input);
    return result(env, output);
}

JNIEXPORT jbyteArray JNICALL JNI(updateCheck)(JNIEnv *env, jobject self, jbyteArray bytes) {
    (void)self;
    return update_request(env, bytes, omni_update_check);
}

JNIEXPORT jbyteArray JNICALL JNI(updateFetch)(JNIEnv *env, jobject self, jbyteArray bytes) {
    (void)self;
    return update_request(env, bytes, omni_update_fetch);
}

JNIEXPORT jlong JNICALL JNI(updateProgress)(JNIEnv *env, jobject self) {
    (void)env;
    (void)self;
    return (jlong)omni_update_progress();
}

JNIEXPORT void JNICALL JNI(updateStop)(JNIEnv *env, jobject self) {
    (void)env;
    (void)self;
    omni_update_stop();
}

// Explicit binding list. Kotlin cannot look up arbitrary native symbols.
#define QUERY(name, symbol) \
    extern char *symbol(OmniAppHandle *); \
    JNIEXPORT jbyteArray JNICALL JNI(name)(JNIEnv *env, jobject self, jlong handle) { \
        (void)self; \
        return result(env, symbol((OmniAppHandle *)(intptr_t)handle)); \
    }

#define REQUEST(name, symbol) \
    extern char *symbol(OmniAppHandle *, const char *); \
    JNIEXPORT jbyteArray JNICALL JNI(name)(JNIEnv *env, jobject self, jlong handle, jbyteArray bytes) { \
        (void)self; \
        char *input = argument(env, bytes); \
        if (!input) return NULL; \
        char *output = symbol((OmniAppHandle *)(intptr_t)handle, input); \
        wipe(input, strlen(input)); \
        free(input); \
        return result(env, output); \
    }

QUERY(profile, omni_identity_get_local_account)
REQUEST(updateProfile, omni_identity_update_local_public_profile)
REQUEST(readMediaFile, omni_media_read_file)
QUERY(gate, omni_identity_get_current_profile_gate_summary)
QUERY(profiles, omni_identity_list_local_profiles)
REQUEST(unlock, omni_identity_unlock_current_profile_with_mnemonic)
QUERY(prepareSignOut, omni_identity_prepare_sign_out_current_profile)
REQUEST(confirmSignOut, omni_identity_confirm_sign_out_current_profile)
QUERY(prepareDelete, omni_identity_prepare_delete_current_profile)
REQUEST(confirmDelete, omni_identity_confirm_delete_current_profile)
REQUEST(exportBackup, omni_identity_export_current_database_backup_bundle)
QUERY(recoveryPhrase, omni_android_recovery_phrase)
REQUEST(setPassword, omni_identity_set_local_profile_password)
REQUEST(passwordSummary, omni_identity_get_password_protection_summary)
REQUEST(revealWithPassword, omni_identity_reveal_current_profile_recovery_phrase_with_password)
REQUEST(resetPassword, omni_identity_reset_current_profile_password_with_phrase)
QUERY(discoverMode, omni_discoverability_get_mode)
REQUEST(setDiscoverMode, omni_discoverability_set_mode)
QUERY(nameFindable, omni_discoverability_get_name_findable)
REQUEST(setNameFindable, omni_discoverability_set_name_findable)
REQUEST(searchByName, omni_discoverability_search_by_name)
QUERY(omniId, omni_discoverability_get_omni_id)
QUERY(prepare, omni_identity_prepare_mnemonic)
REQUEST(react, omni_message_react)
REQUEST(restore, omni_identity_restore_account_from_input)
REQUEST(privacy, omni_mesh_connection_privacy_mode_set)
QUERY(getPrivacy, omni_mesh_connection_privacy_mode_get)
QUERY(networkAdapters, omni_mesh_network_adapters_get)

extern int32_t omni_android_adapters(const char *);

JNIEXPORT jboolean JNICALL JNI(adapters)(JNIEnv *env, jobject self, jbyteArray snapshot) {
    (void)self;
    char *text = argument(env, snapshot);
    if (!text) return JNI_FALSE;
    int32_t ok = omni_android_adapters(text);
    free(text);
    return ok ? JNI_TRUE : JNI_FALSE;
}
extern void omni_trace_set_file(const char *);
extern void omni_trace_write(const char *, const char *);

// An empty path turns the developer trace off.
JNIEXPORT void JNICALL JNI(traceFile)(JNIEnv *env, jobject self, jbyteArray path) {
    (void)self;
    char *text = argument(env, path);
    if (!text) return;
    omni_trace_set_file(text);
    free(text);
}

JNIEXPORT void JNICALL JNI(trace)(JNIEnv *env, jobject self, jbyteArray category, jbyteArray message) {
    (void)self;
    char *name = argument(env, category);
    if (!name) return;
    char *text = argument(env, message);
    if (text) {
        omni_trace_write(name, text);
        free(text);
    }
    free(name);
}

extern char *omni_transport_set_link_cost(const char *);

// Process-wide, like the adapters: the congestion controller is chosen when the mesh starts.
JNIEXPORT jboolean JNICALL JNI(linkCost)(JNIEnv *env, jobject self, jbyteArray cost) {
    (void)self;
    char *text = argument(env, cost);
    if (!text) return JNI_FALSE;
    char *error = omni_transport_set_link_cost(text);
    free(text);
    if (error) {
        omni_string_free(error);
        return JNI_FALSE;
    }
    return JNI_TRUE;
}
QUERY(connectionState, omni_mesh_connection_state)
QUERY(startMesh, omni_mesh_start)
QUERY(stopMesh, omni_mesh_stop)
QUERY(invite, omni_mesh_generate_pairing_invite)
REQUEST(acceptInvite, omni_mesh_register_pairing_invite)
QUERY(contacts, omni_contacts_list)
REQUEST(card, omni_contacts_get_card)
REQUEST(rename, omni_contacts_rename)
REQUEST(block, omni_contacts_block)
REQUEST(forget, omni_contacts_forget)
REQUEST(verification, omni_contacts_get_verification_state)
QUERY(myVerification, omni_identity_get_my_verification_payload)
REQUEST(confirmVerification, omni_contacts_confirm_verification)
REQUEST(messageActions, omni_message_actions)
REQUEST(pin, omni_message_pin)
REQUEST(deleteMessage, omni_message_delete)
REQUEST(approve, omni_contacts_approve)
REQUEST(decline, omni_contacts_decline)
REQUEST(startChat, omni_contacts_start_chat)
QUERY(chats, omni_chat_list_thread_projections)
REQUEST(messages, omni_chat_list_messages_page)
REQUEST(summary, omni_chat_get_message_refresh_summary)
REQUEST(send, omni_chat_send_text)
REQUEST(download, omni_android_download)
REQUEST(pauseDownload, omni_chat_pause_attachment_download)
REQUEST(resumeDownload, omni_chat_resume_attachment_download)
REQUEST(cancelDownload, omni_chat_cancel_attachment_download)
// A file by its descriptor, which stays open until the call returns.
#define DESCRIPTOR(name, symbol) \
    extern char *symbol(OmniAppHandle *, const char *, int32_t); \
    JNIEXPORT jbyteArray JNICALL JNI(name)(JNIEnv *env, jobject self, jlong handle, jbyteArray bytes, jint fd) { \
        (void)self; \
        char *input = argument(env, bytes); \
        if (!input) return NULL; \
        char *output = symbol((OmniAppHandle *)(intptr_t)handle, input, fd); \
        wipe(input, strlen(input)); \
        free(input); \
        return result(env, output); \
    }

DESCRIPTOR(stageFile, omni_android_stage)
DESCRIPTOR(exportFile, omni_android_export)
REQUEST(sendFile, omni_chat_send_attachment)
REQUEST(sendFiles, omni_chat_send_attachments)
REQUEST(sendGroupFile, omni_groups_send_attachment)
REQUEST(sendGroupFiles, omni_groups_send_attachments)
REQUEST(fetchShown, omni_chat_fetch_shown_attachment)
REQUEST(clearChat, omni_chat_clear)
REQUEST(chatFiles, omni_chat_files_summary)
REQUEST(deleteChatFiles, omni_chat_files_delete)
QUERY(storageOverview, omni_storage_overview)
REQUEST(retentionPreview, omni_storage_retention_preview)
REQUEST(setRetention, omni_storage_retention_set)
REQUEST(setGroupAvatar, omni_groups_set_avatar)

// A video played while it downloads: reads wait for the bytes, without the core's lock.
REQUEST(openStream, omni_media_stream_open)
extern int64_t omni_media_stream_read(uint64_t, uint64_t, uint8_t *, size_t);
extern void omni_media_stream_close(uint64_t);
JNIEXPORT jint JNICALL JNI(readStream)(JNIEnv *env, jobject self, jlong stream, jlong offset,
                                       jbyteArray out, jint at, jint length) {
    (void)self;
    uint8_t part[65536];
    if (length <= 0) return 0;
    size_t size = (size_t)length < sizeof part ? (size_t)length : sizeof part;
    int64_t count = omni_media_stream_read((uint64_t)stream, (uint64_t)offset, part, size);
    if (count > 0) (*env)->SetByteArrayRegion(env, out, at, (jsize)count, (const jbyte *)part);
    return (jint)count;
}
JNIEXPORT void JNICALL JNI(closeStream)(JNIEnv *env, jobject self, jlong stream) {
    (void)env;
    (void)self;
    omni_media_stream_close((uint64_t)stream);
}
REQUEST(markRead, omni_chat_mark_read)
REQUEST(notifications, omni_notifications_command)
REQUEST(findByOmniId, omni_discoverability_find_by_omni_id)
extern uint64_t omni_notifications_wait_change(uint64_t, uint32_t);
extern void omni_app_background(int32_t);
extern void omni_mesh_network_moved(void);
JNIEXPORT jlong JNICALL JNI(waitNotes)(JNIEnv *env, jobject self, jlong revision, jint timeout) {
    (void)env;
    (void)self;
    return (jlong)omni_notifications_wait_change((uint64_t)revision, (uint32_t)timeout);
}
extern uint64_t omni_data_wait_change(uint64_t, uint32_t);
JNIEXPORT jlong JNICALL JNI(waitData)(JNIEnv *env, jobject self, jlong revision, jint timeout) {
    (void)env;
    (void)self;
    return (jlong)omni_data_wait_change((uint64_t)revision, (uint32_t)timeout);
}
JNIEXPORT void JNICALL JNI(networkMoved)(JNIEnv *env, jobject self) {
    (void)env;
    (void)self;
    omni_mesh_network_moved();
}

JNIEXPORT void JNICALL JNI(background)(JNIEnv *env, jobject self, jboolean background) {
    (void)env;
    (void)self;
    omni_app_background(background);
}

// Groups (group-membership-model.md): a member's own calls; the 1:1 message actions serve groups too.
QUERY(groups, omni_groups_list)
QUERY(groupInvites, omni_groups_list_invites)
REQUEST(createGroup, omni_groups_create)
REQUEST(inviteToGroup, omni_groups_invite)
REQUEST(groupMembers, omni_groups_list_members)
REQUEST(groupMessages, omni_groups_list_messages)
REQUEST(sendGroupText, omni_groups_send_text)
REQUEST(acceptGroup, omni_groups_accept_invite)
REQUEST(declineGroup, omni_groups_decline_invite)
REQUEST(leaveGroup, omni_groups_leave)
REQUEST(deleteGroup, omni_groups_delete_for_everyone)
REQUEST(removeMember, omni_groups_remove_member)
REQUEST(renameGroup, omni_groups_rename)
REQUEST(setGroupAdmin, omni_groups_set_admin)
REQUEST(setNewcomerHistory, omni_groups_set_newcomer_history)
REQUEST(sentGroupInvites, omni_groups_list_sent_invites)
REQUEST(cancelGroupInvite, omni_groups_cancel_invite)

// The account's devices (multi-device-equal-nodes.md, «Устройства»).
QUERY(ownDevices, omni_account_devices_list)
QUERY(acknowledgeDevices, omni_account_devices_acknowledge)
REQUEST(hideRevokedDevices, omni_account_devices_hide_revoked)
REQUEST(revokeDevice, omni_account_device_revoke)
REQUEST(moveAccountKey, omni_account_move_working_key)

// «Связь»: couriers, network nodes and relays. Calls that answer null on success return null here too.
QUERY(couriers, omni_rendezvous_provider_list)
REQUEST(addCourier, omni_rendezvous_provider_add)
QUERY(nodes, omni_network_node_list)
REQUEST(importRelays, omni_network_relay_bundle_import)
QUERY(searchRelays, omni_relay_directory_search)
QUERY(pinnedRelay, omni_pinned_relay_get)
REQUEST(pinRelay, omni_pinned_relay_set)
QUERY(unpinRelay, omni_pinned_relay_clear)
QUERY(queueDiagnostics, omni_queue_diagnostics)

extern char *omni_rendezvous_provider_remove(OmniAppHandle *, int64_t);
extern char *omni_rendezvous_provider_set_mode(OmniAppHandle *, int64_t, const char *);
extern char *omni_network_node_add(OmniAppHandle *, const char *, const char *);
extern char *omni_network_node_remove(OmniAppHandle *, int64_t);
extern char *omni_network_relay_set_shared(OmniAppHandle *, int64_t, int32_t);

JNIEXPORT jbyteArray JNICALL JNI(removeCourier)(JNIEnv *env, jobject self, jlong handle, jlong id) {
    (void)self;
    return result(env, omni_rendezvous_provider_remove((OmniAppHandle *)(intptr_t)handle, id));
}

JNIEXPORT jbyteArray JNICALL JNI(setCourierMode)(JNIEnv *env, jobject self, jlong handle, jlong id, jbyteArray mode) {
    (void)self;
    char *text = argument(env, mode);
    if (!text) return NULL;
    char *output = omni_rendezvous_provider_set_mode((OmniAppHandle *)(intptr_t)handle, id, text);
    free(text);
    return result(env, output);
}

JNIEXPORT jbyteArray JNICALL JNI(addNode)(JNIEnv *env, jobject self, jlong handle, jbyteArray endpoint, jbyteArray label) {
    (void)self;
    char *address = argument(env, endpoint);
    if (!address) return NULL;
    char *name = argument(env, label);
    if (!name) {
        free(address);
        return NULL;
    }
    char *output = omni_network_node_add((OmniAppHandle *)(intptr_t)handle, address, name);
    free(address);
    free(name);
    return result(env, output);
}

JNIEXPORT jbyteArray JNICALL JNI(removeNode)(JNIEnv *env, jobject self, jlong handle, jlong id) {
    (void)self;
    return result(env, omni_network_node_remove((OmniAppHandle *)(intptr_t)handle, id));
}

JNIEXPORT jbyteArray JNICALL JNI(shareNode)(JNIEnv *env, jobject self, jlong handle, jlong id, jboolean shared) {
    (void)self;
    return result(env, omni_network_relay_set_shared((OmniAppHandle *)(intptr_t)handle, id, shared ? 1 : 0));
}

extern char *omni_identity_inspect_account_backup_manifest(const char *);
extern char *omni_app_import_database_backup_bundle(const char *, const char *);

// Opens a backup file with the phrase; no profile is needed (the request carries the phrase).
JNIEXPORT jbyteArray JNICALL JNI(inspectBackup)(JNIEnv *env, jobject self, jbyteArray bytes) {
    (void)self;
    char *input = argument(env, bytes);
    if (!input) return NULL;
    char *output = omni_identity_inspect_account_backup_manifest(input);
    wipe(input, strlen(input));
    free(input);
    return result(env, output);
}

// Replaces the database at the config's path with the inspected backup; no core may be open on it.
JNIEXPORT jbyteArray JNICALL JNI(importBackup)(JNIEnv *env, jobject self, jbyteArray config, jbyteArray bytes) {
    (void)self;
    char *settings = argument(env, config);
    if (!settings) return NULL;
    char *input = argument(env, bytes);
    if (!input) {
        free(settings);
        return NULL;
    }
    char *output = omni_app_import_database_backup_bundle(settings, input);
    free(settings);
    wipe(input, strlen(input));
    free(input);
    return result(env, output);
}

// Calls: the state of them, 1:1 and group.
QUERY(callInbox, omni_calls_get_inbox_snapshot)
REQUEST(placeCall, omni_calls_place_call)
REQUEST(acceptCall, omni_calls_accept_call)
REQUEST(declineCall, omni_calls_decline_call)
REQUEST(hangUpCall, omni_calls_hang_up_call)
REQUEST(muteCall, omni_calls_set_local_mic_muted)
QUERY(groupCalls, omni_groups_call_inbox)
REQUEST(groupCall, omni_groups_call_snapshot)
REQUEST(startGroupCall, omni_groups_start_call)
REQUEST(joinGroupCall, omni_groups_join_call)
REQUEST(leaveGroupCall, omni_groups_leave_call)
REQUEST(dismissGroupCall, omni_groups_dismiss_call)
REQUEST(groupCallState, omni_groups_set_call_media_state)
REQUEST(remoteAccess, omni_contacts_get_remote_access)
REQUEST(requestControl, omni_calls_request_remote_control)
QUERY(controlState, omni_calls_get_screen_control_state)
REQUEST(sendControl, omni_screen_control_send)
REQUEST(sendClipboard, omni_calls_send_clipboard)
QUERY(clipboardState, omni_calls_get_clipboard_state)
QUERY(takeClipboard, omni_calls_take_clipboard)
REQUEST(confirmClipboard, omni_calls_confirm_clipboard)

// The cursor of the computer we control: the newest news of it, and the newest that brought a shape (a
// shape comes once, so later news must not push it out). Filled on the core's thread, emptied by one reader.
extern char *omni_screen_control_set_cursor_sink(OmniAppHandle *, void (*)(void *, const uint8_t *, uintptr_t), void *);
static pthread_mutex_t cursor_lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cursor_news = PTHREAD_COND_INITIALIZER;
static char *cursor_shape, *cursor_last;

static void cursor_come(void *context, const uint8_t *json, uintptr_t size) {
    (void)context;
    char *text = malloc(size + 1);
    if (!text) return;
    memcpy(text, json, size);
    text[size] = 0;
    pthread_mutex_lock(&cursor_lock);
    free(cursor_last);
    cursor_last = NULL;
    if (strstr(text, "\"shape\":{")) {
        free(cursor_shape);
        cursor_shape = text;
    } else cursor_last = text;
    pthread_cond_signal(&cursor_news);
    pthread_mutex_unlock(&cursor_lock);
}

JNIEXPORT void JNICALL JNI(watchCursor)(JNIEnv *env, jobject self, jlong handle, jboolean on) {
    (void)env;
    (void)self;
    pthread_mutex_lock(&cursor_lock);
    free(cursor_shape);
    free(cursor_last);
    cursor_shape = cursor_last = NULL;
    pthread_mutex_unlock(&cursor_lock);
    char *error = omni_screen_control_set_cursor_sink((OmniAppHandle *)(intptr_t)handle, on ? cursor_come : NULL, NULL);
    if (error) omni_string_free(error);
}

// The next news of the cursor, or null after [timeout] ms without any.
JNIEXPORT jbyteArray JNICALL JNI(waitCursor)(JNIEnv *env, jobject self, jint timeout) {
    (void)self;
    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_nsec += (long)(timeout % 1000) * 1000000L;
    until.tv_sec += timeout / 1000 + until.tv_nsec / 1000000000L;
    until.tv_nsec %= 1000000000L;
    pthread_mutex_lock(&cursor_lock);
    while (!cursor_shape && !cursor_last)
        if (pthread_cond_timedwait(&cursor_news, &cursor_lock, &until) != 0) break;
    char **from = cursor_shape ? &cursor_shape : &cursor_last;
    char *text = *from;
    *from = NULL;
    pthread_mutex_unlock(&cursor_lock);
    if (!text) return NULL;
    jsize size = (jsize)strlen(text);
    jbyteArray bytes = (*env)->NewByteArray(env, size);
    if (bytes) (*env)->SetByteArrayRegion(env, bytes, 0, size, (jbyte *)text);
    free(text);
    return bytes;
}

extern uint64_t omni_calls_wait_change(uint64_t, uint32_t);
JNIEXPORT jlong JNICALL JNI(waitCalls)(JNIEnv *env, jobject self, jlong revision, jint timeout) {
    (void)env;
    (void)self;
    return (jlong)omni_calls_wait_change((uint64_t)revision, (uint32_t)timeout);
}

// A call's media, led by the core (call-media-in-core.md).
REQUEST(startMedia, omni_call_media_start)
QUERY(stopMedia, omni_call_media_stop)
QUERY(mediaSnapshot, omni_call_media_snapshot)
REQUEST(mediaCommand, omni_call_media_command)
QUERY(groupLevels, omni_call_media_group_levels)
extern uint64_t omni_call_media_wait_change(OmniAppHandle *, uint64_t, uint64_t);
JNIEXPORT jlong JNICALL JNI(waitMedia)(JNIEnv *env, jobject self, jlong handle, jlong seen, jint timeout) {
    (void)env;
    (void)self;
    return (jlong)omni_call_media_wait_change((OmniAppHandle *)(intptr_t)handle, (uint64_t)seen, (uint64_t)timeout);
}

// What this phone encodes and decodes: the module is asked itself, it needs no profile.
JNIEXPORT jbyteArray JNICALL JNI(mediaProbe)(JNIEnv *env, jobject self) {
    (void)self;
    typedef int (*Probe)(char *, size_t, size_t *);
    void *module = dlopen("libomni_webrtc_media.so", RTLD_NOW | RTLD_LOCAL);
    Probe probe = module ? (Probe)dlsym(module, "omni_webrtc_media_probe_json") : NULL;
    if (!probe) return NULL;
    char text[65536];
    size_t size = 0;
    if (probe(text, sizeof text, &size) != 0) return NULL;
    jsize length = (jsize)strnlen(text, sizeof text);
    jbyteArray bytes = (*env)->NewByteArray(env, length);
    if (bytes) (*env)->SetByteArrayRegion(env, bytes, 0, length, (jbyte *)text);
    return bytes;
}

extern uint64_t omni_call_media_sender_lease_acquire(OmniAppHandle *);
extern uint64_t omni_call_media_receiver_lease_acquire(OmniAppHandle *);
extern uint64_t omni_call_media_group_receiver_lease_acquire(OmniAppHandle *, const char *);
extern void omni_call_media_lease_release(uint64_t);
extern int32_t omni_call_media_sender_push_nv12(uint64_t, const uint8_t *, int32_t, const uint8_t *, int32_t,
                                                int32_t, int32_t, int32_t *, int32_t *);
extern int32_t omni_call_media_receiver_attach_window(uint64_t, void *);
extern int32_t omni_call_media_receiver_render_attached_video(uint64_t, uint8_t *);
extern int32_t omni_call_media_receiver_presented_size(uint64_t, int32_t *, int32_t *);

JNIEXPORT jlong JNICALL JNI(senderLease)(JNIEnv *env, jobject self, jlong handle) {
    (void)env;
    (void)self;
    return (jlong)omni_call_media_sender_lease_acquire((OmniAppHandle *)(intptr_t)handle);
}

// [tag]: whose picture in a group call; null in a 1:1 call.
JNIEXPORT jlong JNICALL JNI(receiverLease)(JNIEnv *env, jobject self, jlong handle, jbyteArray tag) {
    (void)self;
    OmniAppHandle *app = (OmniAppHandle *)(intptr_t)handle;
    if (!tag) return (jlong)omni_call_media_receiver_lease_acquire(app);
    char *text = argument(env, tag);
    if (!text) return 0;
    uint64_t lease = omni_call_media_group_receiver_lease_acquire(app, text);
    free(text);
    return (jlong)lease;
}

JNIEXPORT void JNICALL JNI(releaseLease)(JNIEnv *env, jobject self, jlong lease) {
    (void)env;
    (void)self;
    omni_call_media_lease_release((uint64_t)lease);
}

// One camera picture as Android gives it (YUV_420_888: the colour planes apart or interleaved, in
// either order), handed on as NV12. The buffers live for the length of the call.
JNIEXPORT jint JNICALL JNI(pushFrame)(JNIEnv *env, jobject self, jlong lease, jobject luma, jint luma_stride,
                                      jobject blue, jobject red, jint stride, jint step, jint width, jint height) {
    (void)self;
    const uint8_t *y = (*env)->GetDirectBufferAddress(env, luma);
    const uint8_t *u = (*env)->GetDirectBufferAddress(env, blue);
    const uint8_t *v = (*env)->GetDirectBufferAddress(env, red);
    if (!y || !u || !v || width < 2 || height < 2) return 4;
    const int32_t half_width = width / 2, half_height = height / 2;
    const jlong needed = (jlong)stride * (half_height - 1) + (jlong)(half_width - 1) * step + 1;
    if (step < 1 || luma_stride < width || (*env)->GetDirectBufferCapacity(env, blue) < needed ||
        (*env)->GetDirectBufferCapacity(env, red) < needed ||
        (*env)->GetDirectBufferCapacity(env, luma) < (jlong)luma_stride * (height - 1) + width) return 4;
    int32_t out_width = 0, out_height = 0;
    if (step == 2 && v == u + 1)
        return omni_call_media_sender_push_nv12((uint64_t)lease, y, luma_stride, u, stride, width, height,
                                                &out_width, &out_height);
    uint8_t *colour = malloc((size_t)half_width * 2 * half_height);
    if (!colour) return 6;
    for (int32_t row = 0; row < half_height; ++row) {
        const uint8_t *from_u = u + (size_t)row * stride, *from_v = v + (size_t)row * stride;
        uint8_t *to = colour + (size_t)row * half_width * 2;
        for (int32_t at = 0; at < half_width; ++at) {
            to[2 * at] = from_u[at * step];
            to[2 * at + 1] = from_v[at * step];
        }
    }
    int32_t code = omni_call_media_sender_push_nv12((uint64_t)lease, y, luma_stride, colour, half_width * 2,
                                                    width & ~1, height & ~1, &out_width, &out_height);
    free(colour);
    return code;
}

// The module takes its own reference to the window; null lets go of it before the surface dies.
JNIEXPORT jint JNICALL JNI(attachSurface)(JNIEnv *env, jobject self, jlong lease, jobject surface) {
    (void)self;
    ANativeWindow *window = surface ? ANativeWindow_fromSurface(env, surface) : NULL;
    if (surface && !window) return 4;
    int32_t code = omni_call_media_receiver_attach_window((uint64_t)lease, window);
    if (window) ANativeWindow_release(window);
    return code;
}

// One tick of the picture: the lease's code, and 256 more when a new picture was drawn.
JNIEXPORT jint JNICALL JNI(renderFrame)(JNIEnv *env, jobject self, jlong lease) {
    (void)env;
    (void)self;
    uint8_t drawn = 0;
    int32_t code = omni_call_media_receiver_render_attached_video((uint64_t)lease, &drawn);
    return code | (drawn ? 256 : 0);
}

// Width and height of the picture last drawn, in one number; 0 before the first.
JNIEXPORT jlong JNICALL JNI(pictureSize)(JNIEnv *env, jobject self, jlong lease) {
    (void)env;
    (void)self;
    int32_t width = 0, height = 0;
    if (omni_call_media_receiver_presented_size((uint64_t)lease, &width, &height) != 0) return 0;
    return ((jlong)width << 32) | (uint32_t)height;
}
