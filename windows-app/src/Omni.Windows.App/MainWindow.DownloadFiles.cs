using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// «Скачать выбранное» and an album's «Скачать все», in a 1:1 chat and in a group
// (docs/decisions/multi-file-messages.md): the folder is asked each time, as in Telegram; each file
// is an ordinary download into it.
public sealed partial class MainWindow
{
    private async Task DownloadFilesAsync(IReadOnlyList<MessageRow> rows)
    {
        List<(string MessageId, Core.AttachmentRecord File)> files = rows
            .Where(row => row.Attachment is { } file && MainWindowPresentation.CanDownloadAttachment(file))
            .Select(row => (row.MessageId, row.Attachment!))
            .ToList();
        if (files.Count == 0)
        {
            SetActionStatus(Loc.T("Среди выбранного нет файлов, которые можно скачать сейчас."));
            return;
        }

        string? folder = await PickFolderAsync();
        if (string.IsNullOrWhiteSpace(folder))
        {
            return;
        }

        HashSet<string> taken = new(StringComparer.OrdinalIgnoreCase);
        int started = 0;
        string? firstError = null;
        foreach ((string messageId, Core.AttachmentRecord file) in files)
        {
            string path = DownloadPaths.Unique(folder, file.FileName, taken, File.Exists);
            try
            {
                await Task.Run(() => rustBridge.RequestAttachmentDownload(messageId, path));
                started++;
            }
            catch (Exception ex)
            {
                firstError ??= NormalizeUserError(ex);
            }
        }

        SetActionStatus(firstError is null
            ? Loc.F("Скачивание: {0} {1} в «{2}».", started, DraftFiles.FileWord(started), Path.GetFileName(folder.TrimEnd(Path.DirectorySeparatorChar)))
            : Loc.F("Скачивание: {0} из {1}. Не удалось: {2}", started, files.Count, firstError));
        ShowFilesMoved();
    }
}
