using System.Text.Json;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.ViewModels;
using Windows.ApplicationModel.DataTransfer;

namespace Omni.Windows.App;

public sealed partial class MainWindow
{
    /// Text typed and not sent, by 1:1 chat.
    private readonly Features.Shared.ChatTextDrafts chatTexts = new();

    private async void OnSendClicked(object sender, RoutedEventArgs e)
    {
        string body = MessageInputTextBox.Text.Trim();
        string? peerSelector = GetApprovedCurrentDialogKey();
        bool hasAttachment = HasPendingAttachmentDraft();
        string? answering = chatReplyTo?.MessageId;

        if (string.IsNullOrWhiteSpace(peerSelector))
        {
            SetActionStatus(Loc.T("Чтобы отправить сообщение, откройте проверенный контакт."));
            return;
        }

        if (string.IsNullOrWhiteSpace(body) && !hasAttachment)
        {
            SetActionStatus(Loc.T("Введите сообщение или прикрепите файл."));
            return;
        }

        // Looking into a video takes a moment: a second press meanwhile would send everything twice.
        if (sendingDraft)
        {
            return;
        }

        sendingDraft = true;
        string? textOf = chatTexts.Owner;
        try
        {
            pendingChatAutoScrollToLatest = true;
            if (hasAttachment)
            {
                SetActionStatus(chatDraft.Files.Count > 1 ? Loc.T("Подготовка файлов к отправке...") : Loc.T("Подготовка файла к отправке..."));
                UpdateControlStates();
            }

            // Several files go as albums of up to 12, photos and videos apart from files; the text is the
            // caption of the first (docs/decisions/multi-file-messages.md).
            List<OutgoingFile> files = [];
            RustBridge.SendAttachmentsOutcome? went = null;
            if (hasAttachment)
            {
                files = await chatDraft.ToOutgoingAsync();
                went = await Task.Run(() => rustBridge.SendAttachments(peerSelector, body, files, answering));
            }
            else
            {
                rustBridge.SendText(peerSelector, body, answering);
            }
            MessageInputTextBox.Text = chatTexts.Sent(textOf, body, MessageInputTextBox.Text);
            if (chatReplyTo?.MessageId == answering)
            {
                SetChatReply(null);
            }
            if (went is not null)
            {
                RemoveSentFromAttachmentDraft(went.PathsOf(files));
            }
            // The bubble shows where the message is (sending, delivered…); a line under the input
            // saying "queued" stayed up after it was delivered.
            // The files that did not go stay in the draft: this one says why.
            SetActionStatus(went?.Partly(files, "send_attachments") ?? string.Empty);
            RefreshMessages();
            RefreshQueueDiagnostics();
            WakeChatRefresh();
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Ошибка отправки: {0}", ex.Message));
            RefreshMessages();
            RefreshQueueDiagnostics();
            WakeChatRefresh();
        }
        finally
        {
            sendingDraft = false;
        }

        RefreshTransportStatus();
        UpdateControlStates();
    }

    private bool sendingDraft;

    /// Recordings that did not go wait over the field of their chat.
    private readonly Features.Shared.UnsentRecordings unsentRecordings = new();

    private void ShowUnsentRecording()
        => ChatComposerBorder.ShowUnsent(unsentRecordings.First(windowState.CurrentPeerKey));

    /// A voice or a video message from the composer: it answers what the text would have answered.
    private void OnChatVoiceRecorded(object? sender, Features.Shared.VoiceRecording recording)
        => _ = SendRecordingAsync(windowState.CurrentPeerKey, new(recording, null, chatReplyTo?.MessageId));

    private void OnChatVideoNoteRecorded(object? sender, Features.Shared.VideoNoteRecording recording)
        => _ = SendRecordingAsync(windowState.CurrentPeerKey, new(null, recording, chatReplyTo?.MessageId));

    private void OnUnsentRecordingRetried(object? sender, EventArgs e)
    {
        string? chat = windowState.CurrentPeerKey;
        if (unsentRecordings.Take(chat) is { } recording)
        {
            _ = SendRecordingAsync(chat, recording);
        }
    }

    private void OnUnsentRecordingDropped(object? sender, EventArgs e)
    {
        _ = unsentRecordings.Take(windowState.CurrentPeerKey);
        ShowUnsentRecording();
    }

    private async Task SendRecordingAsync(string? chat, Features.Shared.UnsentRecording recording)
    {
        if (chat is null)
        {
            return;
        }

        string profile = windowState.Onboarding.ActiveProfileId ?? string.Empty;
        ShowUnsentRecording();
        if (GetApprovedCurrentDialogKey() is not { Length: > 0 } peerSelector)
        {
            unsentRecordings.Keep(chat, recording with { Why = Loc.T("сначала проверьте контакт.") });
            ShowUnsentRecording();
            return;
        }

        try
        {
            pendingChatAutoScrollToLatest = true;
            await Task.Run(() =>
            {
                string file = recording.Voice is { } voice
                    ? rustBridge.StageVoiceRecording(voice.Packets, voice.Waveform)
                    : rustBridge.StageVideoNote(recording.Video!.Video, recording.Video.Preview);
                rustBridge.SendAttachment(peerSelector, string.Empty, file, null, false, recording.ReplyTo,
                    asVoice: recording.Voice is not null, asVideoNote: recording.Video is not null);
            });
            if (chatReplyTo?.MessageId == recording.ReplyTo)
            {
                SetChatReply(null);
            }
            SetActionStatus(string.Empty);
        }
        catch (Exception ex)
        {
            // The profile was left meanwhile: nothing of it waits in the next one.
            if (profile == (windowState.Onboarding.ActiveProfileId ?? string.Empty))
            {
                unsentRecordings.Keep(chat, recording with { Why = NormalizeUserError(ex) });
                ShowUnsentRecording();
            }
        }

        RefreshMessages();
        RefreshQueueDiagnostics();
        WakeChatRefresh();
    }

    // The message the next one answers, shown over the field until it goes or the cross is pressed.
    private Features.Shared.MessageRow? chatReplyTo;

    private void OnMessageReplyRequested(object? sender, Features.Shared.MessageRow row) => SetChatReply(row);

    private void OnMessageReactionChosen(object? sender, string emoji)
    {
        if (sender is not Features.Shared.MessageBubble { Row: { } row })
        {
            return;
        }

        try
        {
            rustBridge.ReactToMessage(row.MessageId, emoji);
            RefreshMessages();
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось поставить реакцию: {0}", ex.Message));
        }
    }

    private void SetChatReply(Features.Shared.MessageRow? row)
    {
        chatReplyTo = row;
        if (row is null)
        {
            ChatComposerBorder.ClearReply();
            return;
        }

        string text = row.Body.Length > 0 ? row.Body : row.AttachmentLabel;
        ChatComposerBorder.ShowReply(row.IsOutgoing ? Loc.T("Вы") : ChatIdentityTitleTextBlock.Text, text.Length > 0 ? text : Loc.T("Сообщение"));
    }

    /// A quote goes to its message when the open part of the transcript holds it.
    private void OnMessageQuoteOpened(object? sender, Features.Shared.MessageRow row)
    {
        if (messageItems.FirstOrDefault(item => item.MessageId == row.QuotedMessageId) is { } target)
        {
            MessagesListView.ScrollIntoView(target, ScrollIntoViewAlignment.Leading);
        }
        else
        {
            SetActionStatus(Loc.T("Это сообщение выше в истории: прокрутите к нему."));
        }
    }

    private void OnMessageInputTextChanged(object sender, TextChangedEventArgs e)
        => UpdateControlStates();

    private bool HasPendingAttachmentDraft()
        => !chatDraft.IsEmpty;

    private static string BuildStagedAttachmentFileName(string originalFileName)
    {
        string extension = Path.GetExtension(originalFileName);
        if (string.IsNullOrWhiteSpace(extension) || extension.Length > 16)
        {
            extension = ".bin";
        }

        return $"omni-attachment-{Guid.NewGuid():N}{extension}";
    }

    private async void OnAttachFilesButtonClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            await PickAttachmentFileAsync();
            WakeChatRefresh();
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось прикрепить файл: {0}", NormalizeUserError(ex)));
            UpdateControlStates();
        }
    }

    private void OnRemoveDraftAttachmentClicked(object sender, RoutedEventArgs e)
    {
        ClearPendingAttachmentDraft();
        WakeChatRefresh();
    }

    private void OnChatMessagesDragLeave(object sender, DragEventArgs e)
    {
        ChatDropOverlayBorder.Visibility = Visibility.Collapsed;
    }

    private void OnChatMessagesDragOver(object sender, DragEventArgs e)
    {
        bool canAccept =
            !string.IsNullOrWhiteSpace(GetAttachableCurrentDialogKey()) &&
            Features.Shared.DroppedFiles.CanAttach(e.DataView);

        if (!canAccept)
        {
            e.AcceptedOperation = DataPackageOperation.None;
            ChatDropOverlayBorder.Visibility = Visibility.Collapsed;
            return;
        }

        e.AcceptedOperation = DataPackageOperation.Copy;
        e.DragUIOverride.Caption = Loc.T("Отпустите, чтобы прикрепить файл");
        ChatDropOverlayBorder.Visibility = Visibility.Visible;
    }

    private async void OnChatMessagesDrop(object sender, DragEventArgs e)
    {
        ChatDropOverlayBorder.Visibility = Visibility.Collapsed;

        if (string.IsNullOrWhiteSpace(GetAttachableCurrentDialogKey()) ||
            !Features.Shared.DroppedFiles.CanAttach(e.DataView))
        {
            return;
        }

        try
        {
            await AttachDroppedToCurrentChatAsync(await Features.Shared.DroppedFiles.ReadAsync(e.DataView));
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось обработать перетаскивание: {0}", NormalizeUserError(ex)));
            WakeChatRefresh();
        }
    }

    /// Ctrl+V of files or a picture in the 1:1 composer: attached as a drop on the chat is.
    private async void OnChatFilesPasted(object? sender, DataPackageView view)
    {
        if (string.IsNullOrWhiteSpace(GetAttachableCurrentDialogKey()))
        {
            return;
        }

        try
        {
            await AttachDroppedToCurrentChatAsync(await Features.Shared.DroppedFiles.ReadAsync(view));
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось вставить файл: {0}", NormalizeUserError(ex)));
            WakeChatRefresh();
        }
    }

    /// Files dropped on (or pasted into) the open 1:1 chat — its thread, its composer, its row in
    /// the list: all of them join the draft, as «Прикрепить» adds them.
    private async Task AttachDroppedToCurrentChatAsync(IReadOnlyList<StorageFile> files)
    {
        if (files.Count == 0)
        {
            SetActionStatus(Loc.T("Прикрепить можно файл или картинку, а не папку."));
            return;
        }

        List<(string Path, string? Name)> staged = new();
        foreach (StorageFile file in files)
        {
            staged.Add((await StageAttachmentSourceAsync(file), file.Name));
        }
        AddToAttachmentDraft(staged);
        if (GetApprovedCurrentDialogKey() is null)
        {
            SetActionStatus(Loc.T("Файлы подготовлены как черновик. Отправка станет доступна после открытия проверенного чата."));
        }
        WakeChatRefresh();
    }

    private void OnAttachmentPhotoClicked(object sender, RoutedEventArgs e)
    {
        if (sender is not FrameworkElement { Tag: string messageId } ||
            TryGetCurrentChatMessage(messageId) is not { Attachment: { } attachment } message)
        {
            return;
        }

        string author = message.Direction.Equals("outgoing", StringComparison.OrdinalIgnoreCase)
            ? Loc.T("Вы")
            : ChatIdentityTitleTextBlock.Text;
        string caption = $"{author} · {MainWindowPresentation.FormatBubbleTime(message.CreatedAtUnixMs)}";
        if (attachment.Presentation is { IsVideo: true })
        {
            OpenVideoViewer(messageId, attachment, caption, () => TryGetCurrentChatMessage(messageId)?.Attachment);
            return;
        }

        if (TryFetchShownFile(message.Id, attachment))
        {
            return;
        }

        if (string.IsNullOrWhiteSpace(attachment.LocalCopyPath))
        {
            SetActionStatus(Loc.T("Фото ещё загружается."));
            return;
        }

        OpenImageViewer(attachment.LocalCopyPath, caption, attachment.FileName);
    }

    /// A tap on a photo, voice or video message that is not here fetches it to its place in the chat.
    private bool TryFetchShownFile(string messageId, AttachmentRecord attachment)
    {
        if (!MainWindowPresentation.ShownFileAwaitsTap(attachment))
        {
            return false;
        }

        _ = FetchAsync();
        return true;

        async Task FetchAsync()
        {
            try
            {
                await Task.Run(() => rustBridge.FetchShownAttachment(messageId));
            }
            catch (Exception ex)
            {
                SetActionStatus(Loc.F("Не удалось скачать: {0}", NormalizeUserError(ex)));
            }
            ShowFilesMoved();
        }
    }

    private async void OnAttachmentCardClicked(object sender, RoutedEventArgs e)
    {
        if (sender is not FrameworkElement element ||
            element.Tag is not string messageId)
        {
            return;
        }

        ChatMessageRecord? message = TryGetCurrentChatMessage(messageId);
        if (message?.Attachment is null)
        {
            SetActionStatus(Loc.T("Сведения о файле недоступны."));
            return;
        }

        ShowAttachmentActions(element, message.Id, message.Attachment);
    }

    /// The menu of a file in a bubble — the 1:1 chat's and a group's alike.
    private void ShowAttachmentActions(FrameworkElement element, string messageId, AttachmentRecord attachment)
    {
        if (TryFetchShownFile(messageId, attachment))
        {
            return;
        }

        attachmentActionsFlyout.Items.Clear();

        // The copy here: saved by the user, kept by Omni, or the file we sent from.
        if (attachment.LocalCopyPath is { Length: > 0 } copyPath && File.Exists(copyPath))
        {
            MenuFlyoutItem openItem = new() { Text = Loc.T("Открыть") };
            openItem.Click += async (_, _) => await OpenLocalFileAsync(copyPath, attachment.FileName, attachment.OpensAsProgram);
            attachmentActionsFlyout.Items.Add(openItem);
        }

        bool hasSavedLocalCopy = !string.IsNullOrWhiteSpace(attachment.LocalCopyPath) || attachment.LocalBlobAvailable;
        if (MainWindowPresentation.CanDownloadAttachment(attachment))
        {
            MenuFlyoutItem downloadItem = new()
            {
                Text = hasSavedLocalCopy ? Loc.T("Сохранить копию") : Loc.T("Скачать"),
            };
            downloadItem.Click += async (_, _) => await RequestAttachmentDownloadAsync(messageId, attachment);
            attachmentActionsFlyout.Items.Add(downloadItem);
        }

        if (MainWindowPresentation.IsAttachmentDownloadRunning(attachment))
        {
            MenuFlyoutItem pauseItem = new() { Text = Loc.T("Приостановить") };
            pauseItem.Click += async (_, _) => await ChangeAttachmentDownloadAsync(
                messageId, rustBridge.PauseAttachmentDownload, Loc.T("Загрузка приостановлена."));
            attachmentActionsFlyout.Items.Add(pauseItem);
        }

        if (MainWindowPresentation.IsAttachmentDownloadPaused(attachment))
        {
            MenuFlyoutItem resumeItem = new() { Text = Loc.T("Продолжить") };
            resumeItem.Click += async (_, _) => await ChangeAttachmentDownloadAsync(
                messageId, rustBridge.ResumeAttachmentDownload, Loc.T("Загрузка продолжается."));
            attachmentActionsFlyout.Items.Add(resumeItem);
        }

        if (MainWindowPresentation.CanCancelAttachmentDownload(attachment))
        {
            MenuFlyoutItem cancelDownloadItem = new() { Text = Loc.T("Отменить загрузку") };
            cancelDownloadItem.Click += async (_, _) => await ChangeAttachmentDownloadAsync(
                messageId, rustBridge.CancelAttachmentDownload, Loc.T("Загрузка отменена."));
            attachmentActionsFlyout.Items.Add(cancelDownloadItem);
        }

        if (MainWindowPresentation.IsAttachmentPreparing(attachment))
        {
            // Nothing was offered yet: the core stops reading the file and the message fails.
            MenuFlyoutItem cancelItem = new()
            {
                Text = Loc.T("Отменить подготовку"),
            };
            cancelItem.Click += async (_, _) => await RevokeAttachmentAccessAsync(messageId);
            attachmentActionsFlyout.Items.Add(cancelItem);
        }

        if (MainWindowPresentation.CanRevokeAttachmentAccess(attachment))
        {
            if (attachmentActionsFlyout.Items.Count > 0)
            {
                attachmentActionsFlyout.Items.Add(new MenuFlyoutSeparator());
            }
            MenuFlyoutItem revokeItem = new()
            {
                Text = Loc.T("Отозвать доступ"),
            };
            revokeItem.Click += async (_, _) => await RevokeAttachmentAccessAsync(messageId);
            attachmentActionsFlyout.Items.Add(revokeItem);
        }

        if (attachmentActionsFlyout.Items.Count == 0)
        {
            MenuFlyoutItem unavailableItem = new()
            {
                Text = attachment.LastError is null or "source_changed" ? Loc.T("Файл недоступен") : attachment.LastError,
                IsEnabled = false,
            };
            attachmentActionsFlyout.Items.Add(unavailableItem);
        }

        attachmentActionsFlyout.Items.Add(new MenuFlyoutSeparator());
        attachmentActionsFlyout.Items.Add(new MenuFlyoutItem { Text = Loc.T("Отмена") });
        attachmentActionsFlyout.ShowAt(element);
    }

    private async Task OpenLocalFileAsync(string path, string fileName, bool opensAsProgram)
    {
        if (opensAsProgram && !await ConfirmOpenProgramAsync(fileName))
        {
            return;
        }

        try
        {
            // A file in Omni's storage (a photo that downloaded by itself) is encrypted at rest: the
            // outside program gets a plain copy, cleared at the next start.
            string openable = await Task.Run(() => MediaFiles.OpenablePath(path, fileName));
            global::Windows.Storage.StorageFile file = await global::Windows.Storage.StorageFile.GetFileFromPathAsync(openable);
            await global::Windows.System.Launcher.LaunchFileAsync(file);
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось открыть файл: {0}", ex.Message));
        }
    }

    /// <summary>
    /// A received file that runs as a program or a script (V-18): opening it is the user's decision,
    /// taken knowing what it is — the name alone may pass for a document.
    /// </summary>
    private async Task<bool> ConfirmOpenProgramAsync(string fileName)
    {
        ContentDialog dialog = new()
        {
            Title = Loc.T("Это программа"),
            Content = new TextBlock
            {
                Text = Loc.F("«{0}» запустится как программа или сценарий и получит те же права, что и вы. ", fileName)
                    + Loc.T("Открывайте, только если ждали именно эту программу от этого человека."),
                TextWrapping = TextWrapping.WrapWholeWords,
            },
            PrimaryButtonText = Loc.T("Запустить"),
            CloseButtonText = Loc.T("Отмена"),
            DefaultButton = ContentDialogButton.Close,
            XamlRoot = Content.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
        };
        try
        {
            return await dialog.ShowAsync() == ContentDialogResult.Primary;
        }
        catch (Exception)
        {
            // Another dialog is already open (WinUI allows one at a time): do not run it.
            return false;
        }
    }

    private void OnOpenContactsFromChatsClicked(object sender, RoutedEventArgs e)
    {
        // «Добавить контакт» goes straight to adding; «Открыть контакты» (people, no conversation yet) to the list.
        AuthenticatedNavigationView.SelectedItem = ContactsNavigationItem;
        ApplyContactsWorkspaceMode(chatPartnerCount > 0 ? ContactsWorkspaceMode.Directory : ContactsWorkspaceMode.Add);
    }

    private void OnChatHeaderMenuClicked(object sender, RoutedEventArgs e)
    {
        if (sender is FrameworkElement element)
        {
            chatHeaderMenuFlyout.ShowAt(element);
        }
    }

    private void OnEndCurrentChatSessionClicked(object sender, RoutedEventArgs e)
    {
        string? dialogKey = GetResolvedCurrentDialogKey();
        if (string.IsNullOrWhiteSpace(dialogKey) || !CanEndCurrentChatSession())
        {
            SetActionStatus(Loc.T("Сначала откройте одобренный чат с активной или возобновляемой сессией."));
            return;
        }

        try
        {
            currentChatSessionSummary = rustBridge.EndChatSession(dialogKey);
            RenderChatSessionSummary(currentChatSessionSummary);
            SetActionStatus(Loc.T("Сессия завершена. Новое подключение поднимется при следующем явном действии."));
            RefreshChatHeaderSummary();
            RefreshQueueDiagnostics();
            WakeChatRefresh();
            RefreshTransportStatus();
            UpdateControlStates();
        }
        catch (Exception ex)
        {
            SetActionStatus(ex.Message);
        }
    }

    private async void OnDeleteCurrentChatContactClicked(object sender, RoutedEventArgs e)
    {
        if (currentChatHeaderSummary?.ContactCard is null)
        {
            SetActionStatus(Loc.T("Сначала откройте чат, привязанный к контакту."));
            return;
        }

        // The one asked about: a pressed notification can open another chat under the question.
        ContactSnapshot asked = currentChatHeaderSummary.ContactCard.Contact;
        if (!await ConfirmForgetContactAsync(MainWindowPresentation.ContactTitle(asked)))
        {
            return;
        }

        try
        {
            ContactSnapshot removed = rustBridge.ForgetContactAndResetPeer(asked.ContactId);
            CloseChatContactInfo();
            if (currentChatHeaderSummary?.ContactCard?.Contact.ContactId == asked.ContactId)
            {
                CloseCurrentChatSelection();
            }
            windowState.SelectedContactId = null;
            selectedContactCard = null;
            ContactsStatusTextBlock.Text = Loc.F("Контакт {0} удалён из памяти.", MainWindowPresentation.ContactTitle(removed));
            SetActionStatus(Loc.F("Контакт {0} удалён из памяти.", MainWindowPresentation.ContactTitle(removed)));
            RefreshContactsList(true);
            RefreshSelectedContactCard();
            RefreshChatHeaderSummary();
            RefreshChatsList(true);
            RefreshMessages(force: true);
            RefreshQueueDiagnostics();
            UpdateCurrentPeerText();
            UpdateControlStates();
            SaveUiState();
        }
        catch (Exception ex)
        {
            SetActionStatus(ex.Message);
        }
    }

}
