using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices.WindowsRuntime;
using System.Text.Json;
using System.Threading;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Windows.ApplicationModel.DataTransfer;
using Windows.Storage;
using Windows.Storage.FileProperties;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Chats;
using Omni.Windows.App.Features.Contacts;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.ViewModels;

namespace Omni.Windows.App;

public sealed partial class MainWindow
{
    private static readonly TimeSpan UiTempFileRetention = TimeSpan.FromDays(1);

    private string? GetApprovedCurrentDialogKey()
    {
        if (!CanComposeInCurrentChat())
        {
            return null;
        }

        return currentChatHeaderSummary?.DialogKey;
    }

    private void UpdateDraftAttachmentUi()
    {
        // «Фото»: shown in the chat, re-encoded; unticked, the picture goes byte for byte as a file.
        ChatComposerBorder.ShowDraft(chatDraft);
        ChatDropOverlayBorder.Visibility = Visibility.Collapsed;
    }

    private void ClearPendingAttachmentDraft(bool preserveStatusText = false)
    {
        foreach (Features.Shared.DraftFile file in chatDraft.Clear())
        {
            DeleteStagedDraftFile(file.Path);
        }
        UpdateDraftAttachmentUi();
        if (!preserveStatusText)
        {
            SetActionStatus(string.Empty);
        }
        UpdateControlStates();
    }

    /// The files just sent leave the draft; ones added while they went stay.
    private void RemoveSentFromAttachmentDraft(IReadOnlyCollection<string> sentPaths)
    {
        for (int index = chatDraft.Files.Count - 1; index >= 0; index--)
        {
            if (sentPaths.Contains(chatDraft.Files[index].Path, StringComparer.OrdinalIgnoreCase) &&
                chatDraft.RemoveAt(index) is { } sent)
            {
                DeleteStagedDraftFile(sent.Path);
            }
        }
        UpdateDraftAttachmentUi();
        UpdateControlStates();
    }

    private void RemoveOneFromAttachmentDraft(int index)
    {
        if (chatDraft.RemoveAt(index) is { } removed)
        {
            DeleteStagedDraftFile(removed.Path);
        }
        UpdateDraftAttachmentUi();
        UpdateControlStates();
    }

    /// Picked, dropped or pasted files join the draft (a folder is not a file).
    private void AddToAttachmentDraft(IReadOnlyList<(string Path, string? Name)> files)
    {
        int added = chatDraft.Add(files);
        UpdateDraftAttachmentUi();
        SetActionStatus(added < files.Count && chatDraft.Files.Count >= Features.Shared.DraftFiles.Max
            ? Loc.F("За раз можно отправить до {0} файлов — остальные добавьте после отправки.", Features.Shared.DraftFiles.Max)
            : string.Empty);
        UpdateControlStates();
    }

    private string GetUiTempDirectoryPath()
        => Path.Combine(appDirectory, "ui-temp");

    private string GetUiTempFilePath(string stagedFileName)
    {
        string tempDirectory = GetUiTempDirectoryPath();
        Directory.CreateDirectory(tempDirectory);
        return Path.Combine(tempDirectory, stagedFileName);
    }

    private void CleanupUiTempDirectory()
    {
        try
        {
            string tempDirectory = GetUiTempDirectoryPath();
            if (!Directory.Exists(tempDirectory))
            {
                return;
            }

            HashSet<string> draftPaths = new(chatDraft.Files.Select(file => Path.GetFullPath(file.Path)), StringComparer.OrdinalIgnoreCase);
            DateTimeOffset cutoff = DateTimeOffset.UtcNow - UiTempFileRetention;
            foreach (string filePath in Directory.EnumerateFiles(tempDirectory, "omni-attachment-*", SearchOption.TopDirectoryOnly))
            {
                string fullPath = Path.GetFullPath(filePath);
                if (draftPaths.Contains(fullPath))
                {
                    continue;
                }

                FileInfo fileInfo = new(fullPath);
                if (fileInfo.LastWriteTimeUtc > cutoff.UtcDateTime)
                {
                    continue;
                }

                try
                {
                    fileInfo.Delete();
                }
                catch
                {
                    // Best-effort cleanup only.
                }
            }
        }
        catch
        {
            // Best-effort cleanup only.
        }
    }

    private Task<string> StageAttachmentSourceAsync(string sourcePath)
    {
        return Task.FromResult(ValidateLocalAttachmentSourcePath(sourcePath));
    }

    private async Task<string> StageAttachmentSourceAsync(StorageFile file)
    {
        if (!string.IsNullOrWhiteSpace(file.Path) && File.Exists(file.Path))
        {
            return ValidateLocalAttachmentSourcePath(file.Path);
        }

        string stagedFileName = BuildStagedAttachmentFileName(file.Name);
        return await StageStorageFileToTempAsync(file, stagedFileName);
    }

    private static string ValidateLocalAttachmentSourcePath(string sourcePath)
    {
        if (string.IsNullOrWhiteSpace(sourcePath))
        {
            throw new InvalidOperationException(Loc.T("Путь к выбранному файлу пуст."));
        }

        FileInfo sourceFileInfo = new(sourcePath);
        if (!sourceFileInfo.Exists ||
            (sourceFileInfo.Attributes & System.IO.FileAttributes.Directory) == System.IO.FileAttributes.Directory)
        {
            throw new InvalidOperationException(Loc.T("Выберите существующий файл, а не папку."));
        }

        return sourceFileInfo.FullName;
    }

    private async Task<string> StageFilePathToTempAsync(string sourcePath, string stagedFileName)
    {
        if (string.IsNullOrWhiteSpace(sourcePath))
        {
            throw new InvalidOperationException(Loc.T("Путь к выбранному файлу пуст."));
        }

        FileInfo sourceFileInfo = new(sourcePath);
        if (!sourceFileInfo.Exists ||
            (sourceFileInfo.Attributes & System.IO.FileAttributes.Directory) == System.IO.FileAttributes.Directory)
        {
            throw new InvalidOperationException(Loc.T("Выберите существующий файл, а не папку."));
        }

        string stagedPath = GetUiTempFilePath(stagedFileName);
        using FileStream sourceStream = new(
            sourceFileInfo.FullName,
            FileMode.Open,
            FileAccess.Read,
            FileShare.ReadWrite | FileShare.Delete,
            bufferSize: 81920,
            useAsync: true);
        using FileStream destinationStream = new(
            stagedPath,
            FileMode.Create,
            FileAccess.Write,
            FileShare.None,
            bufferSize: 81920,
            useAsync: true);

        await sourceStream.CopyToAsync(destinationStream);
        await destinationStream.FlushAsync();
        return stagedPath;
    }

    private async Task<string> StageStorageFileToTempAsync(StorageFile file, string stagedFileName)
    {
        if (!string.IsNullOrWhiteSpace(file.Path) && File.Exists(file.Path))
        {
            return ValidateLocalAttachmentSourcePath(file.Path);
        }

        string stagedPath = GetUiTempFilePath(stagedFileName);
        using Stream sourceStream = (await file.OpenReadAsync()).AsStreamForRead();
        using FileStream destinationStream = new(
            stagedPath,
            FileMode.Create,
            FileAccess.Write,
            FileShare.None,
            bufferSize: 81920,
            useAsync: true);

        await sourceStream.CopyToAsync(destinationStream);
        await destinationStream.FlushAsync();
        return stagedPath;
    }

    /// A draft file Omni copied into its temp folder (a picture dragged out of a browser) goes with
    /// the draft; the person's own files are never touched.
    private void DeleteStagedDraftFile(string sourcePath)
    {
        if (string.IsNullOrWhiteSpace(sourcePath))
        {
            return;
        }

        try
        {
            string tempFolderPath = Path.GetFullPath(GetUiTempDirectoryPath())
                .TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar)
                + Path.DirectorySeparatorChar;
            string fullSourcePath = Path.GetFullPath(sourcePath);
            if (!fullSourcePath.StartsWith(tempFolderPath, StringComparison.OrdinalIgnoreCase))
            {
                return;
            }

            if (File.Exists(fullSourcePath))
            {
                File.Delete(fullSourcePath);
            }
        }
        catch
        {
            // Best-effort cleanup only.
        }
    }

    private async Task PickAttachmentFileAsync()
    {
        if (string.IsNullOrWhiteSpace(GetAttachableCurrentDialogKey()))
        {
            SetActionStatus(Loc.T("Сначала откройте чат, чтобы прикрепить файл."));
            return;
        }

        IReadOnlyList<string> picked = ShowDesktopOpenFilesDialog(
            Loc.T("Выберите файлы"),
            [new DesktopFileDialogFilter(Loc.T("Все файлы (*.*)"), "*.*")],
            Environment.GetFolderPath(Environment.SpecialFolder.MyDocuments));
        if (picked.Count == 0)
        {
            return;
        }

        List<(string Path, string? Name)> files = new();
        foreach (string path in picked)
        {
            files.Add((await StageAttachmentSourceAsync(path), Path.GetFileName(path)));
        }
        AddToAttachmentDraft(files);
        if (GetApprovedCurrentDialogKey() is null)
        {
            SetActionStatus(Loc.T("Файлы подготовлены как черновик. Отправка станет доступна после открытия проверенного чата."));
        }
    }

    private ChatMessageRecord? TryGetCurrentChatMessage(string messageId)
    {
        if (string.IsNullOrWhiteSpace(GetResolvedCurrentDialogKey()))
        {
            return null;
        }

        return currentChatMessagesById.GetValueOrDefault(messageId);
    }

    private async Task RequestAttachmentDownloadAsync(string messageId, AttachmentRecord attachment)
    {
        string extension = Path.GetExtension(attachment.FileName);
        if (string.IsNullOrWhiteSpace(extension))
        {
            extension = ".bin";
        }
        string suggestedFileName = $"{Path.GetFileNameWithoutExtension(attachment.FileName)}{extension}";
        string? destinationPath = ShowDesktopSaveFileDialog(
            Loc.T("Сохранить файл"),
            suggestedFileName,
            [new DesktopFileDialogFilter(Loc.F("Файл (*{0})", extension), $"*{extension}")],
            defaultExtension: extension,
            initialDirectory: Environment.GetFolderPath(Environment.SpecialFolder.MyDocuments));
        if (string.IsNullOrWhiteSpace(destinationPath))
        {
            SetActionStatus(Loc.T("Сохранение файла отменено."));
            return;
        }

        await StartAttachmentDownloadAsync(messageId, destinationPath);
    }

    /// <summary>Скачивание в выбранный путь — общий хвост кнопки и тестового канала.</summary>
    private async Task StartAttachmentDownloadAsync(string messageId, string destinationPath)
    {
        ChatMessageRecord updated;
        try
        {
            updated = await Task.Run(() => rustBridge.RequestAttachmentDownload(messageId, destinationPath));
        }
        catch (Exception ex)
        {
            // Refused before it started (the name is another message's file, no room, a protected
            // folder): the core's reason, the same way «Скачать выбранное» shows it.
            SetActionStatus(Loc.F("Не удалось скачать: {0}", NormalizeUserError(ex)));
            return;
        }
        SetActionStatus(updated.Attachment is null
            ? Loc.T("Копия файла сохранена.")
            : updated.Attachment.LocalBlobAvailable &&
              !updated.Attachment.State.Equals("requested", StringComparison.OrdinalIgnoreCase) &&
              !updated.Attachment.State.Equals("downloading", StringComparison.OrdinalIgnoreCase) &&
              !updated.Attachment.State.Equals("waiting_for_reconnect", StringComparison.OrdinalIgnoreCase) &&
              !updated.Attachment.State.Equals("verifying", StringComparison.OrdinalIgnoreCase)
                ? Loc.T("Копия файла сохранена.")
            : updated.Attachment.State.Equals("requested", StringComparison.OrdinalIgnoreCase)
                ? Loc.T("Запрос на загрузку отправлен.")
                : Loc.T("Загрузка файла началась."));
        ShowFilesMoved();
        RefreshQueueDiagnostics();
        UpdateControlStates();
    }

    /// A file of the open conversation, 1:1 or group, changed its state here: show it now. A group reads its
    /// thread only when something moved in it, and a download that starts moves nothing there.
    private void ShowFilesMoved()
    {
        RefreshMessages();
        GroupConversation.RefreshAfterDownload();
        WakeChatRefresh();
    }

    /// Pause, resume or cancel of a download, from the file's menu.
    private async Task ChangeAttachmentDownloadAsync(string messageId, Func<string, ChatMessageRecord> change, string doneText)
    {
        try
        {
            await Task.Run(() => change(messageId));
            SetActionStatus(doneText);
        }
        catch (InvalidOperationException)
        {
            // The download moved on meanwhile (finished, failed); the refresh below shows where.
            SetActionStatus(Loc.T("Не получилось — загрузка уже в другом состоянии."));
        }
        ShowFilesMoved();
        RefreshQueueDiagnostics();
        UpdateControlStates();
    }

    private async Task RevokeAttachmentAccessAsync(string messageId)
    {
        ChatMessageRecord updated;
        try
        {
            updated = await Task.Run(() => rustBridge.RevokeAttachmentAccess(messageId));
        }
        catch (Exception ex)
        {
            // The message went meanwhile, or its copy could not be deleted.
            SetActionStatus(Loc.F("Не удалось: {0}", NormalizeUserError(ex)));
            return;
        }
        SetActionStatus(updated.Attachment?.State.ToLowerInvariant() switch
        {
            "revoked" => Loc.T("Доступ к файлу отозван."),
            "failed" when updated.Attachment.LastError == "cancelled" => Loc.T("Подготовка файла отменена."),
            _ => Loc.T("Доступ к файлу изменён."),
        });
        RefreshMessages();
        RefreshQueueDiagnostics();
        WakeChatRefresh();
        UpdateControlStates();
    }

}
