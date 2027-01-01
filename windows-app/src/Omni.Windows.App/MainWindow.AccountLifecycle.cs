using System.Linq;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.Features.Notifications;
using Omni.Windows.App.Features.Profiles;
using Omni.Windows.App.ViewModels;
using Windows.Storage;
using Windows.Storage.Pickers;
using WinRT.Interop;

namespace Omni.Windows.App;

public sealed partial class MainWindow
{
    private void PopulateSavedProfiles(SavedProfileList savedProfiles)
    {
        savedProfileItems.Clear();
        foreach (LocalProfileSummary profile in savedProfiles.Profiles)
        {
            savedProfileItems.Add(new SavedProfileListItem(
                profile.ProfileId,
                profile.DisplayName,
                profile.AccountId,
                profile.State,
                MapProfileState(profile.State)));
        }

        if (!string.IsNullOrWhiteSpace(windowState.Onboarding.SelectedProfileId))
        {
            SavedProfilesListView.SelectedItem = savedProfileItems.FirstOrDefault(
                item => item.ProfileId == windowState.Onboarding.SelectedProfileId);
        }

        // The only profile here is the one to open: «Войти» stayed grey until its card was clicked.
        if (SavedProfilesListView.SelectedItem is null && savedProfileItems.Count == 1)
        {
            SavedProfilesListView.SelectedItem = savedProfileItems[0];
        }
    }

    private static string MapProfileState(string state)
        => state.ToLowerInvariant() switch
        {
            "signed_in" => Loc.T("Активен"),
            "signed_out_locked" => Loc.T("Заблокирован"),
            "deleting" => Loc.T("Удаляется"),
            "deleted" => Loc.T("Удалён"),
            _ => state,
        };

    private string? GetCurrentProfileId()
        => windowState.Onboarding.ActiveProfileId;

    private string BuildCurrentProfileSummaryText()
    {
        // Data this profile holds \u2014 a privacy-relevant overview, not the internal lifecycle dump
        // it used to be (profile/account id duplicated the identity summary above; lock state is
        // implied by being here signed-in). Footprint counts only.
        return currentProfileFootprintSummary is null
            ? string.Empty
            : Loc.F("Здесь контактов: {0}, сообщений: {1}.", currentProfileFootprintSummary.ContactsCount, currentProfileFootprintSummary.MessagesCount);
    }

    private void RefreshCurrentLifecycleContracts(bool includeFootprint = false)
    {
        LifecycleRefreshPayload lifecycle = FetchLifecycleRefreshPayload(false);
        ApplyLifecycleRefreshPayload(lifecycle);

        if (includeFootprint || ShouldRefreshCurrentProfileFootprintImmediately())
        {
            ApplyFootprintRefreshPayload(FetchFootprintRefreshPayload(lifecycle.ActiveProfileId));
        }
    }

    private bool ShouldRefreshCurrentProfileFootprintImmediately()
        => windowState.Onboarding.ShellMode == AppShellMode.Authenticated &&
           windowState.CurrentSection is AuthenticatedShellSection.Settings or
               AuthenticatedShellSection.Diagnostics;

    private LifecycleRefreshPayload FetchLifecycleRefreshPayload(bool _includeFootprint)
    {
        try
        {
            LifecycleFastSnapshot snapshot = rustBridge.GetLifecycleFastSnapshot();
            return new LifecycleRefreshPayload(
                snapshot.ActiveProfileId,
                snapshot.LocalAccount,
                snapshot.LocalDevice,
                snapshot.GateSummary,
                snapshot.LifecycleSummary);
        }
        catch
        {
            return new LifecycleRefreshPayload(
                null,
                null,
                null,
                null,
                null);
        }
    }

    private void ApplyLifecycleRefreshPayload(LifecycleRefreshPayload payload)
    {
        windowState.Onboarding.ActiveProfileId = payload.ActiveProfileId;
        ShowLocalAccount(payload.LocalAccount);
        windowState.Onboarding.LocalDevice = payload.LocalDevice;
        currentProfileGateSummary = payload.GateSummary;
        currentProfileLifecycleSummary = payload.LifecycleSummary;
        UpdateIdentityHeader();
    }

    private FootprintRefreshPayload FetchFootprintRefreshPayload(string? profileId)
    {
        if (string.IsNullOrWhiteSpace(profileId))
        {
            return new FootprintRefreshPayload(null, null);
        }

        try
        {
            return new FootprintRefreshPayload(
                profileId,
                rustBridge.GetLocalProfileFootprintSummary(profileId));
        }
        catch
        {
            return new FootprintRefreshPayload(profileId, null);
        }
    }

    private void ApplyFootprintRefreshPayload(FootprintRefreshPayload payload)
    {
        if (!string.Equals(payload.ProfileId, GetCurrentProfileId(), StringComparison.Ordinal))
        {
            return;
        }

        currentProfileFootprintSummary = payload.FootprintSummary;
        UpdateIdentityHeader();
    }

    private void RefreshPasswordProtectionSummary()
    {
        ApplyPasswordProtectionRefreshPayload(FetchPasswordProtectionRefreshPayload(GetCurrentProfileId()));
    }

    private PasswordProtectionRefreshPayload FetchPasswordProtectionRefreshPayload(string? profileId)
    {
        if (string.IsNullOrWhiteSpace(profileId))
        {
            return new PasswordProtectionRefreshPayload(null, null, null);
        }

        try
        {
            return new PasswordProtectionRefreshPayload(
                profileId,
                rustBridge.GetPasswordProtectionSummary(profileId),
                null);
        }
        catch (Exception ex)
        {
            return new PasswordProtectionRefreshPayload(
                profileId,
                null,
                NormalizeUserError(ex));
        }
    }

    private void ApplyPasswordProtectionRefreshPayload(PasswordProtectionRefreshPayload payload)
    {
        currentPasswordProtectionSummary = payload.Summary;
        currentPasswordProtectionErrorText = payload.ErrorText;
        bool passwordSet = payload.Summary?.Enabled == true;
        SettingsSetPasswordPanel.Visibility = passwordSet ? Visibility.Collapsed : Visibility.Visible;
        SettingsChangePasswordPanel.Visibility = passwordSet ? Visibility.Visible : Visibility.Collapsed;

        if (string.IsNullOrWhiteSpace(payload.ProfileId))
        {
            currentPasswordProtectionSummary = null;
            currentPasswordProtectionErrorText = null;
            SettingsPasswordSummaryTextBlock.Text = Loc.T("Пароль не задан.");
            RenderRecoverySummary();
            return;
        }

        if (!string.IsNullOrWhiteSpace(payload.ErrorText))
        {
            SettingsPasswordSummaryTextBlock.Text = MainWindowPresentation.BuildPasswordProtectionSummaryText(
                null,
                payload.ErrorText);
            RenderRecoverySummary();
            return;
        }

        if (payload.Summary is null || !payload.Summary.Enabled)
        {
            SettingsPasswordSummaryTextBlock.Text = MainWindowPresentation.BuildPasswordProtectionSummaryText(
                payload.Summary,
                null);
            RenderRecoverySummary();
            return;
        }

        SettingsPasswordSummaryTextBlock.Text = MainWindowPresentation.BuildPasswordProtectionSummaryText(
            payload.Summary,
            null);
        RenderRecoverySummary();
    }

    private void InitializePicker(object picker)
    {
        InitializeWithWindow.Initialize(picker, WindowNative.GetWindowHandle(this));
    }

    private void PopulateImportAccountScreen(string fileName, string? summaryText = null)
    {
        ImportAccountFileNameTextBlock.Text = fileName;
        ImportAccountFileSummaryTextBlock.Text = summaryText ?? Loc.T("Резервная копия выбрана. Введите фразу восстановления для проверки.");
        ImportAccountMnemonicTextBox.Text = string.Empty;
        ImportAccountStatusTextBlock.Text = Loc.T("Резервная копия выбрана. Введите фразу восстановления.");
    }

    private static string BuildDatabaseBackupSummaryText(AccountExportManifestV1 manifest)
    {
        return
            Loc.F("Профиль: {0}\n", manifest.DisplayName) +
            Loc.F("ID аккаунта: {0}\n", manifest.AccountId) +
            Loc.F("ID профиля: {0}\n", manifest.ProfileId) +
            Loc.F("Название устройства: {0}\n", manifest.DeviceLabel) +
            Loc.F("Дата резервной копии: {0:dd.MM.yyyy HH:mm:ss}", DateTimeOffset.FromUnixTimeMilliseconds(manifest.ExportedAtUnixMs));
    }

    private static string BuildDatabaseBackupFileName(AccountExportManifestV1 manifest)
    {
        string displayName = SanitizeFileName(manifest.DisplayName);
        string accountId = SanitizeFileName(manifest.AccountId);
        string timestamp = DateTimeOffset.Now.ToString("yyyyMMdd-HHmmss");
        return $"omni-backup-{displayName}-{accountId}-{timestamp}.omnibackup";
    }

    private void ClearPendingImportAccountSelection(bool keepStatus = false)
    {
        windowState.Onboarding.PendingImportFileName = null;
        windowState.Onboarding.PendingImportFilePath = null;
        backupImportSession.Clear();
        ImportAccountFileNameTextBlock.Text = Loc.T("Файл не выбран.");
        ImportAccountFileSummaryTextBlock.Text = string.Empty;
        ImportAccountMnemonicTextBox.Text = string.Empty;
        if (!keepStatus)
        {
            ImportAccountStatusTextBlock.Text = Loc.T("Выберите файл копии и введите фразу восстановления.");
        }
        UpdateControlStates();
    }

    private void QueueDangerousActionPreview(DangerousActionPreview preview)
    {
        // The confirmation dialog shows the preview; the card no longer repeats it.
        pendingDangerousActionPreview = preview;
        UpdateControlStates();
    }

    private void ClearDangerousActionPreview()
    {
        pendingDangerousActionPreview = null;
        UpdateControlStates();
    }

    private void SuspendAuthenticatedRefresh()
    {
        StopAuthenticatedRefreshLoop();
    }

    private void ResumeAuthenticatedRefreshIfNeeded(bool shouldResume)
    {
        if (shouldResume &&
            windowState.Onboarding.ShellMode == AppShellMode.Authenticated &&
            !IsAuthenticatedRefreshLoopRunning())
        {
            StartAuthenticatedRefreshLoop();
            // The core stops the mesh with the profile's runtime before signing out or deleting; when
            // that did not complete, the profile stays and needs its mesh back (no-op if it runs).
            TryStartMeshOverlay();
        }
    }

    private bool IsDeletedProfileExitComplete(string profileId)
    {
        try
        {
            return rustBridge.GetLocalProfileSummary(profileId) is null;
        }
        catch
        {
            return false;
        }
    }

    private bool IsSignedOutProfileExitComplete(string profileId)
    {
        try
        {
            LocalProfileSummary? summary = rustBridge.GetLocalProfileSummary(profileId);
            if (summary is null)
            {
                return true;
            }

            return rustBridge.GetActiveProfileId() is null &&
                summary.State.Equals("signed_out_locked", StringComparison.OrdinalIgnoreCase);
        }
        catch
        {
            return false;
        }
    }

    private async Task<(bool Confirmed, string? ConfirmationToken)> ConfirmDangerousActionAsync(
        DangerousActionPreview preview,
        string primaryButtonText)
    {
        string consequenceText = preview.Consequences.Count == 0
            ? string.Empty
            : "\n\n" + string.Join("\n", preview.Consequences.Select(value => $"• {Loc.Core(value)}"));
        StackPanel dialogContent = new()
        {
            Spacing = 12,
        };
        dialogContent.Children.Add(new TextBlock
        {
            Text = $"{Loc.Core(preview.Summary)}{consequenceText}",
            TextWrapping = TextWrapping.WrapWholeWords,
        });
        if (preview.RequiresConfirmation)
        {
            dialogContent.Children.Add(new TextBlock
            {
                Text = Loc.F("Нажатие кнопки «{0}» подтвердит это действие.", primaryButtonText),
                TextWrapping = TextWrapping.WrapWholeWords,
            });
        }
        ContentDialog dialog = new()
        {
            Title = Loc.Core(preview.Title),
            Content = dialogContent,
            PrimaryButtonText = primaryButtonText,
            CloseButtonText = Loc.T("Отмена"),
            XamlRoot = Content.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
        };

        bool confirmed = await dialog.ShowAsync() == ContentDialogResult.Primary;
        return (
            confirmed,
            confirmed && preview.RequiresConfirmation
                ? preview.ConfirmationToken
                : null);
    }

    private void ReleaseActiveProfileAvatarResourcesForDelete()
    {
        DeletePendingPublicAvatarSourceFile();
        pendingPublicAvatarSourcePath = null;
        pendingPublicAvatarDisplayName = null;
        pendingPublicAvatarClearRequested = false;
        IdentityAvatarImage.Source = null;
        SettingsProfileAvatarImage.Source = null;
        avatarImageCache.Clear();
    }

    private void ReleaseProfileBoundShellResourcesForDelete()
    {
        CancelTranscriptLoads();
        chatRefreshService.ResetAllDialogState();
        ClearCurrentChatMessageCache();
        messageItems.Clear();
        chatThreadItems.Clear();
        contactItems.Clear();
        filteredContactItems.Clear();
        pendingContactItems.Clear();
        approvedContactItems.Clear();
        declinedContactItems.Clear();
        CloseGroupConversation(clearSelection: true);
        // What was typed and picked for this profile's chats, and its notifications with their reply boxes.
        GroupConversation.ForgetDrafts();
        chatTexts.Clear();
        unsentRecordings.Clear();
        ChatComposerBorder.ShowUnsent(null);
        MessageInputTextBox.Text = string.Empty;
        ClearPendingAttachmentDraft(preserveStatusText: true);
        NotificationToasts.RemoveAllChats();
        // Names this profile gave people, its workspace page, its unsaved proxy rules.
        ForgetMemberLooks();
        WorkspacesSectionHost.Forget();
        ProxySectionHost.Forget();
        ChatsListView.SelectedItem = null;
        FilteredContactsListView.SelectedItem = null;
        selectedContactCard = null;
        currentChatHeaderSummary = null;
        currentChatSecuritySummary = null;
        currentChatSessionSummary = null;
        lastTransportSnapshot = null;
        lastQueueDiagnosticsSnapshot = null;
        windowState.LastRenderedChatSignature = string.Empty;
        windowState.LastRenderedContactSignature = string.Empty;
        windowState.LastObservedContactRefreshSignature = string.Empty;
        lastRenderedPeerSignature = string.Empty;
        lastRenderedDiscoveryNetworkSettingsSignature = string.Empty;
        pendingChatAutoScrollToLatest = false;
    }

    private void RestoreActiveProfileVisualsAfterDeleteFailure()
    {
        try
        {
            windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
            windowState.Onboarding.LocalAccount = rustBridge.GetLocalAccount();
            windowState.Onboarding.LocalDevice = rustBridge.GetLocalDevice();
            RefreshCurrentLifecycleContracts(includeFootprint: true);
            UpdateIdentityHeader();
            RenderIdentityAvatar();
            RenderLocalPublicProfileEditor(preserveDraft: false);
        }
        catch
        {
            // Best-effort recovery only. The original delete error is more important than a stale avatar preview.
        }
    }

    private void ReturnToInitialShellAfterProfileExit(string statusText)
    {
        StopAuthenticatedRefreshLoop();
        DropCallsOfLeftProfile();
        TryStopMeshOverlay();
        ReleaseProfileBoundShellResourcesForDelete();
        windowState.CurrentPeerKey = null;
        windowState.CurrentTransportPeerKey = null;
        windowState.SelectedContactId = null;
        windowState.Onboarding.ActiveProfileId = null;
        windowState.Onboarding.SelectedProfileId = null;
        windowState.Onboarding.PendingRecoveryPhraseV2 = null;
        windowState.Onboarding.LocalAccount = null;
        windowState.Onboarding.LocalDevice = null;
        currentProfileGateSummary = null;
        currentProfileLifecycleSummary = null;
        currentProfileFootprintSummary = null;
        currentPasswordProtectionSummary = null;
        currentPasswordProtectionErrorText = null;
        savedProfileItems.Clear();
        SavedProfilesListView.SelectedItem = null;
        ClearDangerousActionPreview();
        ReleaseActiveProfileAvatarResourcesForDelete();

        SavedProfileList savedProfiles = rustBridge.ListLocalProfiles();
        PopulateSavedProfiles(savedProfiles);
        windowState.Onboarding.LocalAccount = rustBridge.GetLocalAccount();
        windowState.Onboarding.LocalDevice = rustBridge.GetLocalDevice();
        RefreshCurrentLifecycleContracts();
        windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
        UpdateIdentityHeader();

        bool hasSavedProfiles = savedProfiles.Profiles.Count > 0;
        bool hasSignedInProfile = currentProfileLifecycleSummary?.IsUnlocked == true;
        if (!hasSavedProfiles)
        {
            ShowOnboardingStep(OnboardingStep.Welcome, statusText);
            return;
        }

        if (!hasSignedInProfile)
        {
            ShowOnboardingStep(OnboardingStep.ProfileChooser, statusText);
            return;
        }

        EnterAuthenticatedShell(statusText);
    }

    private async void OnSettingsSignOutClicked(object sender, RoutedEventArgs e)
    {
        string? profileId = GetCurrentProfileId();
        if (string.IsNullOrWhiteSpace(profileId))
        {
            SettingsStatusTextBlock.Text = Loc.T("Не удалось определить активный профиль для выхода.");
            return;
        }

        bool shouldResumeRefresh = IsAuthenticatedRefreshLoopRunning();
        SuspendAuthenticatedRefresh();
        bool completed = false;

        try
        {
            DangerousActionPreview? preview = await Task.Run(() => rustBridge.PreviewSignOutProfile(profileId));
            if (preview is null)
            {
                SettingsStatusTextBlock.Text = Loc.T("Не удалось подготовить подтверждение выхода.");
                return;
            }

            QueueDangerousActionPreview(preview);
            (bool confirmed, string? confirmationToken) =
                await ConfirmDangerousActionAsync(preview, Loc.T("Выйти"));
            if (!confirmed)
            {
                SettingsStatusTextBlock.Text = Loc.T("Выход отменён.");
                return;
            }
            if (preview.RequiresConfirmation && string.IsNullOrWhiteSpace(confirmationToken))
            {
                SettingsStatusTextBlock.Text = Loc.T("Не удалось подготовить подтверждение для выхода.");
                return;
            }

            try
            {
                await Task.Run(() => rustBridge.ConfirmSignOutProfile(profileId, confirmationToken));
                try
                {
                    ReturnToInitialShellAfterProfileExit(Loc.T("Вы вышли из профиля."));
                }
                catch
                {
                    await BootAsync();
                    OnboardingStatusTextBlock.Text = Loc.T("Вы вышли из профиля.");
                }
                completed = true;
            }
            catch when (IsSignedOutProfileExitComplete(profileId))
            {
                try
                {
                    ReturnToInitialShellAfterProfileExit(Loc.T("Вы вышли из профиля."));
                }
                catch
                {
                    await BootAsync();
                    OnboardingStatusTextBlock.Text = Loc.T("Вы вышли из профиля.");
                }
                completed = true;
            }
        }
        catch (Exception ex)
        {
            SettingsStatusTextBlock.Text = Loc.F("Не удалось подготовить выход: {0}", NormalizeUserError(ex));
        }
        finally
        {
            ResumeAuthenticatedRefreshIfNeeded(shouldResumeRefresh && !completed);
            UpdateControlStates();
        }
    }

    private async void OnSettingsDeleteLocalProfileClicked(object sender, RoutedEventArgs e)
    {
        string? profileId = GetCurrentProfileId();
        if (string.IsNullOrWhiteSpace(profileId))
        {
            SettingsStatusTextBlock.Text = Loc.T("Не удалось определить активный профиль для удаления.");
            return;
        }

        bool shouldResumeRefresh = IsAuthenticatedRefreshLoopRunning();
        SuspendAuthenticatedRefresh();
        bool completed = false;
        bool profileDeleted = false;
        bool avatarResourcesReleased = false;

        try
        {
            DangerousActionPreview? preview = await Task.Run(() => rustBridge.PreviewDeleteLocalProfile(profileId));
            if (preview is null)
            {
                SettingsStatusTextBlock.Text = Loc.T("Не удалось подготовить подтверждение удаления.");
                return;
            }

            QueueDangerousActionPreview(preview);
            (bool confirmed, string? confirmationToken) =
                await ConfirmDangerousActionAsync(preview, Loc.T("Удалить с устройства"));
            if (!confirmed)
            {
                SettingsStatusTextBlock.Text = Loc.T("Удаление отменено.");
                return;
            }
            if (preview.RequiresConfirmation && string.IsNullOrWhiteSpace(confirmationToken))
            {
                SettingsStatusTextBlock.Text = Loc.T("Не удалось подготовить подтверждение для удаления.");
                return;
            }

            try
            {
                ReleaseProfileBoundShellResourcesForDelete();
                ReleaseActiveProfileAvatarResourcesForDelete();
                avatarResourcesReleased = true;
                await Task.Run(() => rustBridge.ConfirmDeleteLocalProfile(profileId, confirmationToken));
                profileDeleted = true;
                try
                {
                    ReturnToInitialShellAfterProfileExit(Loc.T("Профиль удалён с этого компьютера."));
                }
                catch
                {
                    await BootAsync();
                    OnboardingStatusTextBlock.Text = Loc.T("Профиль удалён с этого компьютера.");
                }
                completed = true;
            }
            catch when (IsDeletedProfileExitComplete(profileId))
            {
                profileDeleted = true;
                try
                {
                    ReturnToInitialShellAfterProfileExit(Loc.T("Профиль удалён с этого компьютера."));
                }
                catch
                {
                    await BootAsync();
                    OnboardingStatusTextBlock.Text = Loc.T("Профиль удалён с этого компьютера.");
                }
                completed = true;
            }
        }
        catch (Exception ex)
        {
            if (avatarResourcesReleased && !profileDeleted)
            {
                RestoreActiveProfileVisualsAfterDeleteFailure();
            }
            SettingsStatusTextBlock.Text = Loc.F("Не удалось удалить профиль: {0}", NormalizeUserError(ex));
        }
        finally
        {
            ResumeAuthenticatedRefreshIfNeeded(shouldResumeRefresh && !completed);
            UpdateControlStates();
        }
    }

    private async void OnSettingsSetPasswordClicked(object sender, RoutedEventArgs e)
    {
        string? profileId = GetCurrentProfileId();
        if (string.IsNullOrWhiteSpace(profileId))
        {
            SettingsStatusTextBlock.Text = Loc.T("Нельзя установить пароль без активного профиля.");
            return;
        }

        string password = SettingsNewPasswordBox.Password.Trim();
        if (string.IsNullOrWhiteSpace(password))
        {
            SettingsStatusTextBlock.Text = Loc.T("Введите пароль.");
            return;
        }

        try
        {
            await Task.Run(() => rustBridge.SetLocalProfilePassword(profileId, password));
            SettingsNewPasswordBox.Password = string.Empty;
            RefreshPasswordProtectionSummary();
            SettingsStatusTextBlock.Text = Loc.T("Пароль задан.");
        }
        catch (Exception ex)
        {
            SettingsStatusTextBlock.Text = Loc.F("Не удалось установить пароль: {0}", NormalizeUserError(ex));
        }
    }

    private async void OnSettingsChangePasswordClicked(object sender, RoutedEventArgs e)
    {
        string? profileId = GetCurrentProfileId();
        if (string.IsNullOrWhiteSpace(profileId))
        {
            SettingsStatusTextBlock.Text = Loc.T("Нельзя изменить пароль без активного профиля.");
            return;
        }

        string currentPassword = SettingsCurrentPasswordBox.Password.Trim();
        string newPassword = SettingsChangePasswordBox.Password.Trim();
        if (string.IsNullOrWhiteSpace(currentPassword) || string.IsNullOrWhiteSpace(newPassword))
        {
            SettingsStatusTextBlock.Text = Loc.T("Введите текущий и новый пароль.");
            return;
        }

        try
        {
            await Task.Run(() => rustBridge.ChangeLocalProfilePassword(profileId, currentPassword, newPassword));
            SettingsCurrentPasswordBox.Password = string.Empty;
            SettingsChangePasswordBox.Password = string.Empty;
            RefreshPasswordProtectionSummary();
            SettingsStatusTextBlock.Text = Loc.T("Пароль изменён.");
        }
        catch (Exception ex)
        {
            SettingsStatusTextBlock.Text = Loc.F("Не удалось изменить пароль: {0}", NormalizeUserError(ex));
        }
    }

    private async void OnSettingsRemovePasswordClicked(object sender, RoutedEventArgs e)
    {
        string? profileId = GetCurrentProfileId();
        if (string.IsNullOrWhiteSpace(profileId))
        {
            SettingsStatusTextBlock.Text = Loc.T("Нельзя удалить пароль без активного профиля.");
            return;
        }

        string currentPassword = SettingsCurrentPasswordBox.Password.Trim();
        if (string.IsNullOrWhiteSpace(currentPassword))
        {
            SettingsStatusTextBlock.Text = Loc.T("Введите текущий пароль для удаления.");
            return;
        }

        try
        {
            await Task.Run(() => rustBridge.RemoveLocalProfilePassword(profileId, currentPassword));
            SettingsCurrentPasswordBox.Password = string.Empty;
            RefreshPasswordProtectionSummary();
            SettingsStatusTextBlock.Text = Loc.T("Пароль убран.");
        }
        catch (Exception ex)
        {
            SettingsStatusTextBlock.Text = Loc.F("Не удалось удалить пароль: {0}", NormalizeUserError(ex));
        }
    }

    private static string NormalizeUserError(Exception ex)
    {
        string message = ex.Message;
        if (message.Contains("connection attempt timed out", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Внешний адрес не ответил. Проверьте, что порт открыт через UPnP, проброс порта или firewall.");
        }

        if (message.Contains("transport backend did not respond", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Транспорт не успел завершить подключение. Проверьте доступность адреса и попробуйте ещё раз.");
        }

        if (message.Contains("invalid", StringComparison.OrdinalIgnoreCase) &&
            message.Contains("password", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Неверный пароль. Проверьте текущий пароль и попробуйте ещё раз.");
        }

        if (message.Contains("mnemonic", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Неверная мнемоническая фраза. Проверьте фразу восстановления и попробуйте ещё раз.");
        }

        if (message.Contains("profile", StringComparison.OrdinalIgnoreCase) &&
            message.Contains("not", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Профиль не найден или уже удалён.");
        }

        return message;
    }

    /// <summary>
    /// Папка данных перенесена с другого компьютера: ключ базы запечатан той машиной, открыть её
    /// здесь можно фразой восстановления одного из профилей в ней. <c>true</c> — база открыта или
    /// стёрта («Начать заново»), загрузку можно повторить; <c>false</c> — загрузка остановлена.
    /// </summary>
    // The open «Открыть данные фразой» dialog, for the test channel (`boot.lock`, `boot.unlock`).
    private ContentDialog? bootLockDialog;
    private TextBox? bootLockPhraseBox;
    private string? bootLockErrorText;
    private ContentDialogResult? bootLockForcedResult;

    private async Task<bool> OpenDatabaseFromAnotherMachineAsync()
    {
        string LockedText = Loc.T("Данные Omni перенесены с другого компьютера и зашифрованы его ключом.");
        // Boot runs from the first activation, before the window's content is loaded (no XamlRoot
        // yet), or without a window at all (OMNI_START_HIDDEN): the question waits for the window.
        if (Content is FrameworkElement root && root.XamlRoot is null)
        {
            BootStatusTextBlock.Text = Loc.F("{0} Нужна фраза восстановления.", LockedText);
            TaskCompletionSource loaded = new();
            void OnLoaded(object sender, RoutedEventArgs e) => loaded.TrySetResult();
            root.Loaded += OnLoaded;
            if (root.XamlRoot is null)
            {
                await loaded.Task;
            }

            root.Loaded -= OnLoaded;
        }

        string? errorText = null;
        while (true)
        {
            TextBox phraseBox = new()
            {
                PlaceholderText = Loc.T("24 слова через пробел"),
                TextWrapping = TextWrapping.Wrap,
                IsSpellCheckEnabled = false,
                MinHeight = 64,
            };
            StackPanel body = new() { Spacing = 12 };
            body.Children.Add(new TextBlock
            {
                Text = Loc.F("{0} Введите фразу восстановления любого профиля, который был на том компьютере, — после этого данные будут открываться здесь без фразы.", LockedText),
                TextWrapping = TextWrapping.WrapWholeWords,
            });
            body.Children.Add(phraseBox);
            if (errorText is not null)
            {
                TextBlock errorBlock = new()
                {
                    Text = errorText,
                    TextWrapping = TextWrapping.WrapWholeWords,
                };
                if (Application.Current.Resources.TryGetValue("SystemFillColorCriticalBrush", out object? brush)
                    && brush is Microsoft.UI.Xaml.Media.Brush critical)
                {
                    errorBlock.Foreground = critical;
                }

                body.Children.Add(errorBlock);
            }

            ContentDialog dialog = new()
            {
                Title = Loc.T("Открыть данные фразой"),
                Content = body,
                PrimaryButtonText = Loc.T("Открыть"),
                SecondaryButtonText = Loc.T("Начать заново"),
                CloseButtonText = Loc.T("Выйти"),
                DefaultButton = ContentDialogButton.Primary,
                XamlRoot = Content.XamlRoot,
                RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
            };
            bootLockDialog = dialog;
            bootLockPhraseBox = phraseBox;
            bootLockErrorText = errorText;
            bootLockForcedResult = null;
            ContentDialogResult result = await dialog.ShowAsync();
            result = bootLockForcedResult ?? result;
            bootLockDialog = null;
            bootLockPhraseBox = null;
            if (result == ContentDialogResult.Primary)
            {
                string phrase = phraseBox.Text;
                try
                {
                    BootStatusTextBlock.Text = Loc.T("Открываем данные фразой восстановления...");
                    await Task.Run(() => rustBridge.UnlockDatabaseWithMnemonic(phrase));
                    return true;
                }
                catch (Exception ex)
                {
                    errorText = NormalizeUserError(ex);
                    continue;
                }
            }

            if (result == ContentDialogResult.Secondary)
            {
                ContentDialog confirm = new()
                {
                    Title = Loc.T("Начать заново?"),
                    Content = new TextBlock
                    {
                        Text = Loc.T("Перенесённые данные (профили, переписка, файлы) будут удалены с этого компьютера. Профиль можно будет восстановить по фразе, но переписка из этих данных пропадёт."),
                        TextWrapping = TextWrapping.WrapWholeWords,
                    },
                    PrimaryButtonText = Loc.T("Удалить и начать заново"),
                    CloseButtonText = Loc.T("Назад"),
                    DefaultButton = ContentDialogButton.Close,
                    XamlRoot = Content.XamlRoot,
                    RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
                };
                if (await confirm.ShowAsync() != ContentDialogResult.Primary)
                {
                    continue;
                }

                BootStatusTextBlock.Text = Loc.T("Удаляем перенесённые данные...");
                await Task.Run(() => rustBridge.ResetLocalData());
                return true;
            }

            Application.Current.Exit();
            return false;
        }
    }

    private static bool ShouldOfferDatabaseResetForInitFailure(string message)
        => message.Contains("пустой дескриптор", StringComparison.OrdinalIgnoreCase)
           || message.Contains("initialized", StringComparison.OrdinalIgnoreCase)
           || message.Contains("инициал", StringComparison.OrdinalIgnoreCase);
}


