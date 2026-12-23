namespace Omni.Windows.App.Core;

internal static partial class NativeMethods
{
    private static void LoadChatDeviceExports()
    {
        LoadExport(ref omniChatSendText, nameof(omni_chat_send_text));
        LoadExport(ref omniMessageReact, nameof(omni_message_react));
        LoadExport(ref omniMessageDelete, nameof(omni_message_delete));
        LoadExport(ref omniChatClear, nameof(omni_chat_clear));
        LoadExport(ref omniChatFilesSummary, nameof(omni_chat_files_summary));
        LoadExport(ref omniChatFilesDelete, nameof(omni_chat_files_delete));
        LoadExport(ref omniStorageOverview, nameof(omni_storage_overview));
        LoadExport(ref omniStorageRetentionPreview, nameof(omni_storage_retention_preview));
        LoadExport(ref omniStorageRetentionSet, nameof(omni_storage_retention_set));
        LoadExport(ref omniMessagePin, nameof(omni_message_pin));
        LoadExport(ref omniMessageActions, nameof(omni_message_actions));
        LoadExport(ref omniChatSendAttachment, nameof(omni_chat_send_attachment));
        LoadExport(ref omniChatSendAttachments, nameof(omni_chat_send_attachments));
        LoadExport(ref omniChatRequestAttachmentDownload, nameof(omni_chat_request_attachment_download));
        LoadExport(ref omniChatRevokeAttachmentAccess, nameof(omni_chat_revoke_attachment_access));
        LoadExport(ref omniChatPauseAttachmentDownload, nameof(omni_chat_pause_attachment_download));
        LoadExport(ref omniChatFetchShownAttachment, nameof(omni_chat_fetch_shown_attachment));
        LoadExport(ref omniChatResumeAttachmentDownload, nameof(omni_chat_resume_attachment_download));
        LoadExport(ref omniChatCancelAttachmentDownload, nameof(omni_chat_cancel_attachment_download));
        LoadExport(ref omniChatListMessages, nameof(omni_chat_list_messages));
        LoadExport(ref omniChatListMessagesPage, nameof(omni_chat_list_messages_page));
        LoadExport(ref omniChatGetHeaderSummary, nameof(omni_chat_get_header_summary));
        LoadExport(ref omniChatGetScreenSnapshot, nameof(omni_chat_get_screen_snapshot));
        LoadExport(ref omniChatOpenSessionLease, nameof(omni_chat_open_session_lease));
        LoadExport(ref omniChatMarkRead, nameof(omni_chat_mark_read));
        LoadExport(ref omniChatEndSession, nameof(omni_chat_end_session));
        LoadExport(ref omniChatListThreadProjections, nameof(omni_chat_list_thread_projections));
        LoadExport(ref omniChatGetThreadListRefreshSummary, nameof(omni_chat_get_thread_list_refresh_summary));
        LoadExport(ref omniChatGetSecuritySummary, nameof(omni_chat_get_security_summary));
        LoadExport(ref omniChatGetMessageRefreshSummary, nameof(omni_chat_get_message_refresh_summary));
        LoadExport(ref omniChatGetMessageDelta, nameof(omni_chat_get_message_delta));
        LoadExport(ref omniChatGetMessageSecurityDetails, nameof(omni_chat_get_message_security_details));
        LoadExport(ref omniChatGetMessageSecurityDetailsBatch, nameof(omni_chat_get_message_security_details_batch));
    }
}
