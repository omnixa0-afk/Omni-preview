using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text.Json;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Profiles;
using Omni.Windows.App.ViewModels;
using Windows.Storage;
using Windows.Storage.Pickers;

namespace Omni.Windows.App;

public sealed partial class MainWindow
{
    private void OnShowCreateAccountClicked(object sender, RoutedEventArgs e)
    {
        windowState.Onboarding.SelectedProfileId = null;
        SavedProfilesListView.SelectedItem = null;
        ShowOnboardingStep(OnboardingStep.CreateAccount, string.Empty);
    }

    private void OnShowRestoreAccountClicked(object sender, RoutedEventArgs e)
    {
        windowState.Onboarding.SelectedProfileId = null;
        SavedProfilesListView.SelectedItem = null;
        windowState.Onboarding.RecoveryPreview = null;
        RestoreScenarioSummaryTextBlock.Text = Loc.T("Фразу проверим, прежде чем что-то менять на компьютере.");
        ShowOnboardingStep(OnboardingStep.RestoreAccount, string.Empty);
    }

    private void OnShowImportAccountClicked(object sender, RoutedEventArgs e)
    {
        windowState.Onboarding.SelectedProfileId = null;
        SavedProfilesListView.SelectedItem = null;
        ShowOnboardingStep(OnboardingStep.ImportAccount, string.Empty);
        if (!string.IsNullOrWhiteSpace(windowState.Onboarding.PendingImportFilePath))
        {
            PopulateImportAccountScreen(
                windowState.Onboarding.PendingImportFileName ?? Loc.T("Выбранный файл"));
        }
    }

    private void OnBackToWelcomeClicked(object sender, RoutedEventArgs e)
    {
        ClearPendingImportAccountSelection();
        if (savedProfileItems.Count > 0)
        {
            ShowOnboardingStep(OnboardingStep.ProfileChooser, string.Empty);
            return;
        }

        ShowOnboardingStep(OnboardingStep.Welcome, string.Empty);
    }

    private void OnSavedProfilesSelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (SavedProfilesListView.SelectedItem is SavedProfileListItem item)
        {
            windowState.Onboarding.SelectedProfileId = item.ProfileId;
        }
        else
        {
            windowState.Onboarding.SelectedProfileId = null;
        }

        UpdateControlStates();
    }

    private async void OnOpenSavedProfileClicked(object sender, RoutedEventArgs e)
    {
        if (string.IsNullOrWhiteSpace(windowState.Onboarding.SelectedProfileId))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Выберите профиль для входа.");
            return;
        }

        SavedProfileListItem? selected = savedProfileItems.FirstOrDefault(
            value => value.ProfileId == windowState.Onboarding.SelectedProfileId);
        if (selected is null)
        {
            OnboardingStatusTextBlock.Text = Loc.T("Выберите профиль для входа.");
            return;
        }

        try
        {
            await Task.Run(() => rustBridge.ReopenLocalProfile(selected.ProfileId));
            RefreshCurrentLifecycleContracts();
            windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
            windowState.Onboarding.LocalAccount = rustBridge.GetLocalAccount();
            windowState.Onboarding.LocalDevice = rustBridge.GetLocalDevice();
            UpdateIdentityHeader();
            UnlockPasswordBox.Password = string.Empty;
            UnlockMnemonicTextBox.Text = string.Empty;

            UnlockProfileTitleTextBlock.Text = Loc.F("Профиль: {0}", selected.DisplayName);
            EnterAuthenticatedShell(Loc.T("Профиль открыт."));
        }
        catch (Exception ex)
        {
            OnboardingStatusTextBlock.Text = Loc.F("Не удалось открыть профиль: {0}", NormalizeUserError(ex));
        }
    }

    private async void OnDeleteSavedProfileFromChooserClicked(object sender, RoutedEventArgs e)
    {
        if (string.IsNullOrWhiteSpace(windowState.Onboarding.SelectedProfileId))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Выберите профиль для удаления с устройства.");
            return;
        }

        string profileId = windowState.Onboarding.SelectedProfileId;

        try
        {
            DangerousActionPreview? preview = rustBridge.PreviewDeleteLocalProfile(profileId);
            if (preview is not null)
            {
                OnboardingStatusTextBlock.Text = Loc.Core(preview.Title);
            }

            if (preview is null)
            {
                OnboardingStatusTextBlock.Text = Loc.T("Не удалось подготовить подтверждение удаления.");
                return;
            }

            (bool confirmed, string? confirmationToken) =
                await ConfirmDangerousActionAsync(preview, Loc.T("Удалить с устройства"));
            if (!confirmed)
            {
                OnboardingStatusTextBlock.Text = Loc.T("Удаление отменено.");
                return;
            }
            if (preview.RequiresConfirmation && string.IsNullOrWhiteSpace(confirmationToken))
            {
                OnboardingStatusTextBlock.Text = Loc.T("Не удалось подготовить подтверждение для удаления.");
                return;
            }

            bool deleteCompleted = false;
            try
            {
                ReleaseProfileBoundShellResourcesForDelete();
                ReleaseActiveProfileAvatarResourcesForDelete();
                await Task.Run(() => rustBridge.ConfirmDeleteLocalProfile(profileId, confirmationToken));
                deleteCompleted = true;
            }
            catch when (IsDeletedProfileExitComplete(profileId))
            {
                deleteCompleted = true;
            }

            if (!deleteCompleted)
            {
                throw new InvalidOperationException(Loc.T("Не удалось удалить профиль с устройства."));
            }

            try
            {
                ReturnToInitialShellAfterProfileExit(Loc.T("Профиль удалён с этого компьютера."));
            }
            catch
            {
                await BootAsync();
                OnboardingStatusTextBlock.Text = Loc.T("Профиль удалён с этого компьютера.");
            }
        }
        catch (Exception ex)
        {
            OnboardingStatusTextBlock.Text = Loc.F("Не удалось удалить профиль: {0}", NormalizeUserError(ex));
        }
        finally
        {
            UpdateControlStates();
        }
    }

    private void OnBackToChooserClicked(object sender, RoutedEventArgs e)
        => ShowOnboardingStep(OnboardingStep.ProfileChooser, string.Empty);

    private async void OnUnlockWithPasswordClicked(object sender, RoutedEventArgs e)
    {
        if (string.IsNullOrWhiteSpace(GetCurrentProfileId()))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Сначала откройте профиль из списка.");
            return;
        }

        string password = UnlockPasswordBox.Password.Trim();
        if (string.IsNullOrWhiteSpace(password))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Введите пароль для входа.");
            return;
        }

        try
        {
            isOnboardingBusy = true;
            UpdateControlStates();

            await Task.Run(() => rustBridge.UnlockCurrentProfileWithPassword(password));
            RefreshCurrentLifecycleContracts();
            windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
            windowState.Onboarding.LocalAccount = rustBridge.GetLocalAccount();
            windowState.Onboarding.LocalDevice = rustBridge.GetLocalDevice();
            UpdateIdentityHeader();
            EnterAuthenticatedShell(Loc.T("Профиль разблокирован по паролю."));
        }
        catch (Exception ex)
        {
            OnboardingStatusTextBlock.Text = Loc.F("Не удалось разблокировать профиль: {0}", NormalizeUserError(ex));
        }
        finally
        {
            isOnboardingBusy = false;
            UnlockPasswordBox.Password = string.Empty;
            UpdateControlStates();
        }
    }

    private async void OnUnlockWithMnemonicClicked(object sender, RoutedEventArgs e)
    {
        if (string.IsNullOrWhiteSpace(GetCurrentProfileId()))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Сначала откройте профиль из списка.");
            return;
        }

        string mnemonic = UnlockMnemonicTextBox.Text.Trim();
        if (string.IsNullOrWhiteSpace(mnemonic))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Введите фразу восстановления.");
            return;
        }

        try
        {
            isOnboardingBusy = true;
            UpdateControlStates();

            await Task.Run(() => rustBridge.UnlockCurrentProfileWithMnemonic(mnemonic));
            RefreshCurrentLifecycleContracts();
            windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
            windowState.Onboarding.LocalAccount = rustBridge.GetLocalAccount();
            windowState.Onboarding.LocalDevice = rustBridge.GetLocalDevice();
            UpdateIdentityHeader();
            EnterAuthenticatedShell(Loc.T("Профиль разблокирован по фразе восстановления."));
        }
        catch (Exception ex)
        {
            OnboardingStatusTextBlock.Text = Loc.F("Не удалось разблокировать профиль: {0}", NormalizeUserError(ex));
        }
        finally
        {
            isOnboardingBusy = false;
            UnlockMnemonicTextBox.Text = string.Empty;
            UpdateControlStates();
        }
    }

    private async void OnCreateAccountClicked(object sender, RoutedEventArgs e)
    {
        string displayName = CreateDisplayNameTextBox.Text.Trim();
        string deviceLabel = CreateDeviceLabelTextBox.Text.Trim();

        if (string.IsNullOrWhiteSpace(displayName))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Введите имя.");
            return;
        }

        if (string.IsNullOrWhiteSpace(deviceLabel))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Введите название устройства.");
            return;
        }

        try
        {
            isOnboardingBusy = true;
            UpdateControlStates();

            CreateAccountResponse response = await Task.Run(() => rustBridge.CreateAccount(displayName, deviceLabel));
            LocalAccountSnapshot account = response.Account;
            LocalDeviceSnapshot? device = rustBridge.GetLocalDevice();

            windowState.Onboarding.LocalAccount = account;
            windowState.Onboarding.LocalDevice = device;
            windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
            windowState.Onboarding.PendingRecoveryPhraseV2 = response.InitialRecoveryPhraseV2;
            PopulateSavedProfiles(rustBridge.ListLocalProfiles());
            RefreshCurrentLifecycleContracts();
            UpdateIdentityHeader();
            PopulateRecoveryScreen(account, response.InitialRecoveryPhraseV2);
            ShowOnboardingStep(OnboardingStep.RecoveryPhrase, string.Empty);
        }
        catch (Exception ex)
        {
            OnboardingStatusTextBlock.Text = Loc.F("Не удалось создать локальный профиль: {0}", NormalizeUserError(ex));
        }
        finally
        {
            isOnboardingBusy = false;
            UpdateControlStates();
        }
    }

    private async void OnRestoreAccountClicked(object sender, RoutedEventArgs e)
    {
        string displayName = RestoreDisplayNameTextBox.Text.Trim();
        string mnemonic = RestoreRecoveryPhraseTextBox.Text.Trim();
        string deviceLabel = RestoreDeviceLabelTextBox.Text.Trim();

        if (string.IsNullOrWhiteSpace(displayName) ||
            string.IsNullOrWhiteSpace(mnemonic) ||
            string.IsNullOrWhiteSpace(deviceLabel))
        {
            OnboardingStatusTextBlock.Text = Loc.T("Заполните все поля восстановления.");
            return;
        }

        try
        {
            isOnboardingBusy = true;
            UpdateControlStates();
            RecoveryInputSummary recoveryPreview = await Task.Run(() =>
                rustBridge.InspectRecoveryInput(mnemonic, displayName, deviceLabel));
            windowState.Onboarding.RecoveryPreview = recoveryPreview;
            string previewText = Presentation.RecoveryText.ForPreview(recoveryPreview.Conflict, recoveryPreview.CanRestore);
            RestoreScenarioSummaryTextBlock.Text = previewText;

            if (!recoveryPreview.CanRestore)
            {
                OnboardingStatusTextBlock.Text = previewText;
                return;
            }

            LocalAccountSnapshot account = await Task.Run(() => rustBridge.RestoreLocalProfileFromMnemonic(
                displayName,
                mnemonic,
                deviceLabel));
            LocalDeviceSnapshot? device = rustBridge.GetLocalDevice();

            windowState.Onboarding.LocalAccount = account;
            windowState.Onboarding.LocalDevice = device;
            windowState.Onboarding.ActiveProfileId = rustBridge.GetActiveProfileId();
            windowState.Onboarding.PendingRecoveryPhraseV2 = null;
            PopulateSavedProfiles(rustBridge.ListLocalProfiles());
            RefreshCurrentLifecycleContracts();
            UpdateIdentityHeader();
            EnterAuthenticatedShell(Loc.T("Новый локальный профиль восстановлен."));
        }
        catch (Exception ex)
        {
            OnboardingStatusTextBlock.Text = Loc.F("Не удалось восстановить локальный профиль: {0}", NormalizeUserError(ex));
        }
        finally
        {
            isOnboardingBusy = false;
            UpdateControlStates();
        }
    }

    private async void OnSaveRecoveryClicked(object sender, RoutedEventArgs e)
    {
        LocalAccountSnapshot? accountSnapshot = windowState.Onboarding.LocalAccount;
        RecoveryPhraseV2? recoveryPhraseV2 = windowState.Onboarding.PendingRecoveryPhraseV2;
        try
        {
            // Throws on a wrong password.
            recoveryPhraseV2 ??= await PromptForRecoveryPhraseAsync(showRecoveryDialog: false);
            if (recoveryPhraseV2 is null)
            {
                return;
            }

            string recoveryDirectory = GetRecoveryDirectory();
            Directory.CreateDirectory(recoveryDirectory);

            string accountId =
                accountSnapshot?.Descriptor.AccountId ?? "account";
            string fileName = $"omni-recovery-{SanitizeFileName(accountId)}.json";
            string filePath = Path.Combine(recoveryDirectory, fileName);
            string payload = JsonSerializer.Serialize(
                recoveryPhraseV2,
                OmniJsonSerializerContext.Default.RecoveryPhraseV2);
            File.WriteAllText(filePath, payload);

            SetRecoverySaveStatus(Loc.F("Файл сохранён: {0}", filePath));
        }
        catch (Exception ex)
        {
            SetRecoverySaveStatus(Loc.F("Не удалось сохранить файл: {0}", ex.Message));
        }
    }

    private async void OnExportAccountClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            AccountExportManifestV1? manifest = await Task.Run(() => rustBridge.GetCurrentAccountExportManifest());
            if (manifest is null)
            {
                SettingsExportStatusTextBlock.Text = Loc.T("Сначала откройте локальный профиль.");
                return;
            }

            FolderPicker picker = new();
            picker.FileTypeFilter.Add("*");
            InitializePicker(picker);

            StorageFolder? folder = await picker.PickSingleFolderAsync();
            if (folder is null)
            {
                SettingsExportStatusTextBlock.Text = Loc.T("Выбор папки отменён.");
                return;
            }

            string fileName = BuildDatabaseBackupFileName(manifest);
            string destinationPath = Path.Combine(folder.Path, fileName);
            await Task.Run(() => rustBridge.ExportCurrentDatabaseBackupBundle(destinationPath));

            SettingsExportStatusTextBlock.Text = Loc.F("Резервная копия сохранена: {0}. Открыть её можно только этим аккаунтом или по фразе восстановления.", destinationPath);
        }
        catch (Exception ex)
        {
            SettingsExportStatusTextBlock.Text = Loc.F("Не удалось сохранить резервную копию: {0}", NormalizeUserError(ex));
        }
    }

    private async void OnChooseImportAccountFileClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            string? importPath = ShowDesktopOpenFileDialog(
                Loc.T("Выберите резервную копию аккаунта"),
                [
                    new DesktopFileDialogFilter(Loc.T("Резервные копии Omni (*.omnibackup;*.db)"), "*.omnibackup;*.db;*.sqlite;*.sqlite3"),
                    new DesktopFileDialogFilter(Loc.T("Все файлы (*.*)"), "*.*"),
                ],
                Environment.GetFolderPath(Environment.SpecialFolder.MyDocuments));

            if (string.IsNullOrWhiteSpace(importPath))
            {
                ImportAccountStatusTextBlock.Text = Loc.T("Выбор резервной копии отменён.");
                return;
            }

            FileInfo file = new(importPath);
            if (!file.Exists || (file.Attributes & System.IO.FileAttributes.Directory) == System.IO.FileAttributes.Directory)
            {
                throw new InvalidOperationException(Loc.T("Выберите существующий файл резервной копии."));
            }

            windowState.Onboarding.PendingImportFilePath = file.FullName;
            windowState.Onboarding.PendingImportFileName = file.Name;
            backupImportSession.SelectFile(file.FullName);
            PopulateImportAccountScreen(file.Name);
            ShowOnboardingStep(OnboardingStep.ImportAccount, Loc.T("Копия выбрана — введите фразу восстановления."));
        }
        catch (Exception ex)
        {
            ImportAccountStatusTextBlock.Text = Loc.F("Не удалось открыть резервную копию: {0}", NormalizeUserError(ex));
            ClearPendingImportAccountSelection(keepStatus: true);
        }
    }

    private async void OnImportAccountClicked(object sender, RoutedEventArgs e)
    {
        string? backupPath = windowState.Onboarding.PendingImportFilePath;
        if (string.IsNullOrWhiteSpace(backupPath))
        {
            ImportAccountStatusTextBlock.Text = Loc.T("Сначала выберите резервную копию.");
            return;
        }

        string mnemonic = ImportAccountMnemonicTextBox.Text.Trim();
        if (string.IsNullOrWhiteSpace(mnemonic))
        {
            ImportAccountStatusTextBlock.Text = Loc.T("Введите фразу восстановления.");
            return;
        }

        try
        {
            isOnboardingBusy = true;
            UpdateControlStates();

            AccountBackupInspection backupInspection = await Task.Run(() =>
                rustBridge.InspectAccountBackupManifest(backupPath, mnemonic));
            backupImportSession.RecordInspection(backupPath, backupInspection);

            ImportAccountStatusTextBlock.Text = Loc.T("Резервная копия проверена. Заменяем локальную базу данных...");
            await Task.Run(() => rustBridge.ImportDatabaseBackup(
                backupPath,
                backupImportSession.GetRequiredInspectionToken(backupPath)));
            ClearPendingImportAccountSelection(keepStatus: true);
            await BootAsync();
            ImportAccountStatusTextBlock.Text = Loc.F("Резервная копия восстановлена: {0}.", backupInspection.Manifest.DisplayName);
        }
        catch (Exception ex)
        {
            string problem = Loc.F("Не удалось восстановить резервную копию: {0}", NormalizeUserError(ex));
            if (!rustBridge.IsInitialized)
            {
                // The core was closed for the replacement and put the old data back: without it no profile opens.
                await BootAsync();
                OnboardingStatusTextBlock.Text = problem;
            }
            ImportAccountStatusTextBlock.Text = problem;
        }
        finally
        {
            isOnboardingBusy = false;
            UpdateControlStates();
        }
    }

    private void OnRecoveryContinueClicked(object sender, RoutedEventArgs e)
    {
        if (windowState.Onboarding.LocalAccount is null)
        {
            OnboardingStatusTextBlock.Text = Loc.T("Сначала создайте профиль.");
            return;
        }

        windowState.Onboarding.PendingRecoveryPhraseV2 = null;
        EnterAuthenticatedShell(string.Empty);
    }

    private async void OnRevealRecoveryClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            RecoveryPhraseV2? recoveryPhraseV2 = await PromptForRecoveryPhraseAsync(showRecoveryDialog: true);
            if (recoveryPhraseV2 is not null)
            {
                SetRecoverySaveStatus(Loc.T("Данные восстановления показаны только в отдельном окне."));
            }
        }
        catch (Exception ex)
        {
            SetRecoverySaveStatus(Loc.F("Не удалось показать данные восстановления: {0}", NormalizeUserError(ex)));
        }
        finally
        {
            UpdateControlStates();
        }
    }

    private async Task<RecoveryPhraseV2?> PromptForRecoveryPhraseAsync(bool showRecoveryDialog)
    {
        if (windowState.Onboarding.PendingRecoveryPhraseV2 is not null)
        {
            if (showRecoveryDialog)
            {
                await ShowRecoveryPhraseDialogAsync(windowState.Onboarding.PendingRecoveryPhraseV2);
            }

            return windowState.Onboarding.PendingRecoveryPhraseV2;
        }

        if (currentPasswordProtectionSummary?.Enabled != true)
        {
            SetRecoverySaveStatus(Loc.T("Сначала включите локальную парольную защиту, чтобы снова открыть данные восстановления."));
            return null;
        }

        if (Content is not FrameworkElement rootElement || rootElement.XamlRoot is null)
        {
            throw new InvalidOperationException(Loc.T("Окно подтверждения пароля пока не готово."));
        }

        PasswordBox passwordBox = new()
        {
            PlaceholderText = Loc.T("Пароль"),
        };
        StackPanel dialogContent = new()
        {
            Spacing = 12,
        };
        dialogContent.Children.Add(new TextBlock
        {
            Text = showRecoveryDialog
                ? Loc.T("Введите локальный пароль, чтобы временно показать данные восстановления.")
                : Loc.T("Введите локальный пароль, чтобы сохранить данные восстановления в файл."),
            TextWrapping = TextWrapping.WrapWholeWords,
        });
        dialogContent.Children.Add(passwordBox);

        ContentDialog dialog = new()
        {
            Title = Loc.T("Подтвердите локальный пароль"),
            Content = dialogContent,
            PrimaryButtonText = Loc.T("Продолжить"),
            CloseButtonText = Loc.T("Отмена"),
            DefaultButton = ContentDialogButton.Primary,
            XamlRoot = rootElement.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
        };

        if (await dialog.ShowAsync() != ContentDialogResult.Primary)
        {
            return null;
        }

        string password = passwordBox.Password.Trim();
        passwordBox.Password = string.Empty;
        if (string.IsNullOrWhiteSpace(password))
        {
            SetRecoverySaveStatus(Loc.T("Пароль."));
            return null;
        }

        RecoveryPhraseV2 recoveryPhraseV2 = await Task.Run(() =>
            rustBridge.RevealCurrentProfileRecoveryPhraseWithPassword(password));

        if (showRecoveryDialog)
        {
            await ShowRecoveryPhraseDialogAsync(recoveryPhraseV2);
        }

        return recoveryPhraseV2;
    }

    private async Task ShowRecoveryPhraseDialogAsync(RecoveryPhraseV2 recoveryPhraseV2)
    {
        if (Content is not FrameworkElement rootElement || rootElement.XamlRoot is null)
        {
            throw new InvalidOperationException(Loc.T("Окно просмотра данных восстановления пока не готово."));
        }

        TextBox mnemonicTextBox = new()
        {
            IsReadOnly = true,
            Text = recoveryPhraseV2.Mnemonic,
        };
        TextBox payloadTextBox = new()
        {
            AcceptsReturn = true,
            IsReadOnly = true,
            MinHeight = 140,
            TextWrapping = TextWrapping.Wrap,
            Text = JsonSerializer.Serialize(
                recoveryPhraseV2,
                OmniJsonSerializerContext.Default.RecoveryPhraseV2),
        };
        StackPanel dialogContent = new()
        {
            Spacing = 12,
        };
        dialogContent.Children.Add(new TextBlock
        {
            Text = Loc.T("Данные восстановления показаны только для этого действия и не сохраняются на экране настроек."),
            TextWrapping = TextWrapping.WrapWholeWords,
        });
        dialogContent.Children.Add(new TextBlock
        {
            Text = Loc.T("Фраза восстановления"),
        });
        dialogContent.Children.Add(mnemonicTextBox);
        dialogContent.Children.Add(new TextBlock
        {
            Text = Loc.T("Полное представление для сохранения"),
        });
        dialogContent.Children.Add(payloadTextBox);

        ContentDialog dialog = new()
        {
            Title = Loc.T("Данные восстановления"),
            Content = dialogContent,
            CloseButtonText = Loc.T("Закрыть"),
            DefaultButton = ContentDialogButton.Close,
            XamlRoot = rootElement.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
        };

        await dialog.ShowAsync();
        mnemonicTextBox.Text = string.Empty;
        payloadTextBox.Text = string.Empty;
    }

    private void SetRecoverySaveStatus(string message)
    {
        RecoverySaveStatusTextBlock.Text = message;
        SettingsStatusTextBlock.Text = message;
    }

    private string GetRecoveryDirectory()
        => Path.Combine(rustBridge.AppDirectory, "recovery");

    private static string SanitizeFileName(string value)
    {
        HashSet<char> invalidChars = Path.GetInvalidFileNameChars().ToHashSet();
        return new string(value.Select(ch => invalidChars.Contains(ch) ? '_' : ch).ToArray());
    }
    private void PopulateRecoveryScreen(LocalAccountSnapshot account, RecoveryPhraseV2 recoveryPhraseV2)
    {
        RecoveryDisplayNameTextBlock.Text = Loc.F("Профиль: {0}", account.Descriptor.DisplayName);
        RecoveryAccountIdTextBlock.Text = Loc.F("ID профиля: {0}", account.Descriptor.AccountId);
        RecoveryPhraseTextBox.Text = recoveryPhraseV2.Mnemonic;
        RecoveryPayloadTextBox.Text = JsonSerializer.Serialize(
            recoveryPhraseV2,
            OmniJsonSerializerContext.Default.RecoveryPhraseV2);
        RecoverySaveStatusTextBlock.Text =
            Loc.T("Сохраните фразу восстановления. Без неё и без устройств восстановить профиль не получится.");
    }

}
