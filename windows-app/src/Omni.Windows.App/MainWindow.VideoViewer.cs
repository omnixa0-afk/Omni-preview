using Microsoft.UI.Windowing;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

/// <summary>
/// A video of a chat, 1:1 or group, on the whole window (Features/Shared/VideoViewer), and the download
/// button on its bubble (docs/decisions/media-messages.md §7).
/// </summary>
public sealed partial class MainWindow
{
    private bool videoViewerWired;

    /// `now` — the file's record as the open conversation has it.
    private void OpenVideoViewer(string messageId, AttachmentRecord attachment, string caption, Func<AttachmentRecord?> now)
    {
        if (!videoViewerWired)
        {
            videoViewerWired = true;
            VideoViewerHost.SaveRequested += (id, file) => _ = RequestAttachmentDownloadAsync(id, file);
            VideoViewerHost.OpenElsewhereRequested += file => _ = OpenLocalFileAsync(file.LocalCopyPath!, file.FileName, file.OpensAsProgram);
            VideoViewerHost.FullScreenRequested += SetVideoFullScreen;
        }

        VideoViewerHost.Show(new VideoToShow(messageId, caption, attachment.MimeType ?? "video/mp4", OpenAsync, now));

        async Task<ChatMediaStream> OpenAsync()
        {
            ChatMediaStream opened = await Task.Run(() =>
            {
                // Playing it needs it: a video not here, or paused, starts to download.
                if (string.IsNullOrWhiteSpace(attachment.LocalCopyPath) && !MainWindowPresentation.IsAttachmentDownloadRunning(attachment))
                {
                    rustBridge.FetchShownAttachment(messageId);
                }

                return rustBridge.OpenMediaStream(messageId);
            });
            ShowFilesMoved();
            return opened;
        }
    }

    private void SetVideoFullScreen(bool on)
    {
        // A call on the whole screen stays there.
        if (callFullScreen)
        {
            return;
        }

        try
        {
            AppWindow.SetPresenter(on ? AppWindowPresenterKind.FullScreen : AppWindowPresenterKind.Default);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("video/fullscreen", "set presenter", ex);
        }
    }

    /// The button on a video: fetch it, pause, go on.
    private void ToggleShownDownload(MessageRow row)
    {
        if (row.Attachment is not { } attachment)
        {
            return;
        }

        if (MainWindowPresentation.IsAttachmentDownloadRunning(attachment))
        {
            _ = ChangeAttachmentDownloadAsync(row.MessageId, rustBridge.PauseAttachmentDownload, Loc.T("Загрузка приостановлена."));
        }
        else if (MainWindowPresentation.IsAttachmentDownloadPaused(attachment))
        {
            _ = ChangeAttachmentDownloadAsync(row.MessageId, rustBridge.ResumeAttachmentDownload, Loc.T("Загрузка продолжается."));
        }
        else
        {
            TryFetchShownFile(row.MessageId, attachment);
        }
    }

    private void CancelShownDownload(MessageRow row)
        => _ = ChangeAttachmentDownloadAsync(row.MessageId, rustBridge.CancelAttachmentDownload, Loc.T("Загрузка отменена."));
}
