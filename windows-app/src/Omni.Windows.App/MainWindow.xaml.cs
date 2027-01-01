using System.Collections.ObjectModel;
using System.Text.Json;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices.WindowsRuntime;
using System.Threading;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml.Media.Imaging;
using Windows.ApplicationModel.DataTransfer;
using Windows.Storage;
using Windows.Storage.FileProperties;
using Windows.Storage.Pickers;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Omni.Windows.App.Features.Chats;
using Omni.Windows.App.Features.Contacts;
using Omni.Windows.App.Features.Profiles;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.ViewModels;

namespace Omni.Windows.App;

public sealed partial class MainWindow : Window
{
    private enum ContactsWorkspaceMode
    {
        Directory,
        Add,
    }

    private enum ContactsFilterMode
    {
        Pending,
        Approved,
        Declined,
    }

    private static readonly TimeSpan TransportRefreshCadence = TimeSpan.FromSeconds(1);
    private static readonly TimeSpan CallRefreshHotCadence = TimeSpan.FromMilliseconds(500);
    // The core wakes the shell when a call changes (MainWindow.CallWake.cs); this is only the backstop.
    private static readonly TimeSpan CallRefreshIdleCadence = TimeSpan.FromSeconds(10);
    private static readonly TimeSpan FootprintRefreshCadence = TimeSpan.FromSeconds(15);
    private static readonly TimeSpan BackgroundRefreshIdleRecheckCadence = TimeSpan.FromSeconds(5);
    // Out of sight (minimized, in the notification area) everything is read at this one coarse pace
    // instead of the parts' own. Calls stay live; back in sight, all of it is read at once.
    private readonly RefreshDeadline outOfSightRefresh = new(TimeSpan.FromSeconds(3), TimeSpan.FromSeconds(30));
    private readonly RustBridge rustBridge;
    private readonly CallVideoService callVideoService;
    private readonly string appDirectory;
    private readonly MainWindowState windowState = new();
    private readonly BackupImportSession backupImportSession = new();
    private readonly ChatRefreshService chatRefreshService = new();
    private readonly StartupPolicyService startupPolicyService = new();
    private readonly ObservableCollection<ChatMessageListItem> messageItems = [];
    private readonly ChatTranscriptPeer transcriptPeer = new();
    private readonly ObservableCollection<ChatThreadListItem> chatThreadItems = [];
    private string chatThreadSearchQuery = string.Empty;
    private readonly Dictionary<string, ChatMessageRecord> currentChatMessagesById = new(StringComparer.Ordinal);
    private readonly Dictionary<string, MessageSecurityDetails> currentChatSecurityDetailsByMessageId = new(StringComparer.Ordinal);
    private readonly Dictionary<string, ChatMessageListItem> currentChatMessageItemsById = new(StringComparer.Ordinal);
    private readonly ObservableCollection<ContactListItem> contactItems = [];
    private readonly ObservableCollection<ContactListItem> filteredContactItems = [];
    private readonly ObservableCollection<ContactListItem> pendingContactItems = [];
    private readonly ObservableCollection<ContactListItem> approvedContactItems = [];
    private readonly ObservableCollection<ContactListItem> declinedContactItems = [];
    private readonly ObservableCollection<SavedProfileListItem> savedProfileItems = [];
    private readonly Dictionary<string, BitmapImage?> avatarImageCache = new(StringComparer.Ordinal);
    private readonly RefreshCoordinator refreshCoordinator;
    private readonly object refreshLoopSync = new();
    private TransportSnapshot? lastTransportSnapshot;
    private QueueDiagnosticsSnapshot? lastQueueDiagnosticsSnapshot;
    private TransportMode cachedConfiguredTransportMode = TransportMode.Quic;
    private ContactCardSnapshot? selectedContactCard;
    private ChatHeaderContactSummary? currentChatHeaderSummary;
    private ChatSecuritySummary? currentChatSecuritySummary;
    private ChatSessionSummary? currentChatSessionSummary;
    // How long the window stays open after the X while media shuts down. See OnAppWindowClosing.
    private const int ShutdownGraceMs = 5_000;
    // How long the window gets to actually disappear after teardown before the process ends itself.
    private const int ShutdownExitGraceMs = 1_500;
    /// The whole teardown, media's own grace included.
    private const int ShutdownTeardownMs = 20_000;
    private bool shutdownStarted;
    private bool shutdownComplete;
    private CallSummary? currentChatCallSummary;
    private CallInboxSnapshot? currentCallInboxSnapshot;
    // Dialog whose call media is being started right now, so the 500 ms call refresh doesn't
    // start a second one on top of it. UI thread only. See StartCallMediaWhenCallIsAnswered.
    private string? callMediaStartingForDialogKey;
    private DangerousActionPreview? pendingDangerousActionPreview;
    private ProfileGateSummary? currentProfileGateSummary;
    private ProfileLifecycleSummary? currentProfileLifecycleSummary;
    private LocalProfileFootprintSummary? currentProfileFootprintSummary;
    private PasswordProtectionSummary? currentPasswordProtectionSummary;
    private string? currentPasswordProtectionErrorText;
    private readonly MenuFlyout chatHeaderMenuFlyout = new();
    private readonly MenuFlyoutItem endChatSessionMenuItem = new();
    // Shown only while the proxy is turned on (MainWindow.Proxy.cs).
    private MenuFlyoutItem useContactProxyMenuItem = new();
    private readonly MenuFlyout contactActionsFlyout = new();
    private readonly MenuFlyout attachmentActionsFlyout = new();
    private readonly IReadOnlyList<CallVideoCodecPreferenceOption> callVideoCodecPreferenceOptions =
    [
        new CallVideoCodecPreferenceOption(CallVideoCodecPreference.Auto, Loc.N("Авто")),
        new CallVideoCodecPreferenceOption(CallVideoCodecPreference.UpToH265, Loc.N("Не новее HEVC")),
        new CallVideoCodecPreferenceOption(CallVideoCodecPreference.H264, Loc.N("Только H.264")),
    ];
    private readonly IReadOnlyList<CallVideoBitratePreferenceOption> callVideoBitratePreferenceOptions =
    [
        new CallVideoBitratePreferenceOption(CallVideoBitratePreference.Economy, Loc.N("Экономно — вдвое меньше")),
        new CallVideoBitratePreferenceOption(CallVideoBitratePreference.Auto, Loc.N("Обычный")),
        new CallVideoBitratePreferenceOption(CallVideoBitratePreference.Max, Loc.N("Больше — до полутора раз")),
    ];
    private readonly IReadOnlyList<CallVideoFrameRatePreferenceOption> callVideoFrameRatePreferenceOptions =
    [
        new CallVideoFrameRatePreferenceOption(CallVideoFrameRatePreference.Fps30, "30"),
        new CallVideoFrameRatePreferenceOption(CallVideoFrameRatePreference.Fps60, "60"),
    ];
    private string lastRenderedPeerSignature = string.Empty;
    private string lastRenderedDiscoveryNetworkSettingsSignature = string.Empty;
    private bool suppressChatSelectionSync;
    private bool suppressContactSelectionSync;
    private bool suppressCallVideoPreferenceSelection;
    private ContactsWorkspaceMode currentContactsWorkspaceMode = ContactsWorkspaceMode.Directory;
    private ContactsFilterMode currentContactsFilterMode = ContactsFilterMode.Approved;
    private bool isOnboardingBusy;
    private bool bootStarted;

    // Window focus state — drives coarse background polling when the user isn't looking.
    private bool isWindowActive = true;
    private string lastRenderedChatHeaderSignature = string.Empty;
    // The files about to go from the 1:1 composer (docs/decisions/multi-file-messages.md).
    private readonly Features.Shared.DraftFiles chatDraft = new();
    private string? pendingPublicAvatarSourcePath;
    private string? pendingPublicAvatarDisplayName;
    private bool pendingPublicAvatarClearRequested;
    private bool isUpdatingPublicProfile;
    private bool pendingChatAutoScrollToLatest;
    private readonly RefreshDeadline lifecycleRefresh = new(TimeSpan.FromSeconds(2), TimeSpan.FromSeconds(10));
    private DateTimeOffset nextTransportRefreshAt = DateTimeOffset.MinValue;
    private DateTimeOffset nextCallRefreshAt = DateTimeOffset.MinValue;
    private readonly RefreshDeadline chatHeaderRefresh = new(TimeSpan.FromMilliseconds(1000), TimeSpan.FromSeconds(1));
    private readonly RefreshDeadline chatListRefresh = new(TimeSpan.FromMilliseconds(1500), TimeSpan.FromSeconds(3));
    private readonly RefreshDeadline messageRefresh = new(TimeSpan.FromMilliseconds(350), TimeSpan.FromSeconds(2));
    private readonly RefreshDeadline queueRefresh = new(TimeSpan.FromMilliseconds(1000), TimeSpan.FromSeconds(2));
    private readonly RefreshDeadline contactsRefresh = new(TimeSpan.FromSeconds(1), TimeSpan.FromSeconds(2));
    private readonly RefreshDeadline settingsRefresh = new(TimeSpan.FromSeconds(2), TimeSpan.FromSeconds(10));
    private DateTimeOffset nextFootprintRefreshAt = DateTimeOffset.MinValue;
    private int refreshLoopGeneration;
    private BackgroundRefreshDomain pendingRefreshWakeDomains = BackgroundRefreshDomain.None;
    private CancellationTokenSource? refreshLoopCancellation;
    private readonly SemaphoreSlim refreshLoopWakeSignal = new(0, 1);

    public MainWindow(string? appDirectory = null)
    {
        this.appDirectory = string.IsNullOrWhiteSpace(appDirectory)
            ? RustBridge.GetDefaultAppDirectory()
        : Path.GetFullPath(appDirectory);
        rustBridge = new RustBridge(this.appDirectory);
        MediaFiles.Attach(rustBridge);
        CleanupUiTempDirectory();
        OwnerDisplayMode.RestoreAfterCrash(this.appDirectory);
        Features.Shared.EmojiFonts.Initialize(this.appDirectory);
        InitializeComponent();
        AuthenticatedNavigationView.SelectionChanged += OnAuthenticatedNavigationSelectionChanged;
        callVideoService = new CallVideoService(
            rustBridge,
            DispatcherQueue,
            LocalCallVideoImage,
            RemoteCallVideoImage,
            RemoteCallVideoSwapChainPanel,
            CallVideoDiagnosticsTextBlock,
            IsWindowInSight);
        callVideoService.StateChanged += OnCallVideoServiceStateChanged;
#if OMNI_DEV_TOOLS
        // Dev-only, no-op unless OMNI_UI_TEST_CHANNEL points at a directory. Not compiled into Release.
        StartUiTestChannelIfEnabled();
#endif
        WireSectionEvents();
        WireKeyboardNavigation();
        refreshCoordinator = new RefreshCoordinator(
            DispatcherQueue,
            FetchBackgroundRefreshAsync,
            ApplyBackgroundRefresh);
        Title = "Omni";
        ApplyWindowIcon();
        // WinUI finishes establishing the native window during the first activation. Reapply the
        // cached icon once then, so the taskbar does not keep the default window-class icon.
        Activated += ReapplyWindowIconOnFirstActivation;
        Closed += (_, _) => ReleaseWindowIcons();
        MenuFlyoutItem openContactProfileMenuItem = new()
        {
            Icon = new FontIcon { Glyph = "\uE77B" },
        };
        Loc.Put(openContactProfileMenuItem, "Text", "Профиль");
        openContactProfileMenuItem.Click += (_, _) => OpenCurrentChatContactProfile();
        chatHeaderMenuFlyout.Items.Add(openContactProfileMenuItem);
        Loc.Put(endChatSessionMenuItem, "Text", "Завершить сессию");
        AutomationProperties.SetAutomationId(endChatSessionMenuItem, "EndChatSessionMenuItem");
        endChatSessionMenuItem.IsEnabled = false;
        endChatSessionMenuItem.Click += OnEndCurrentChatSessionClicked;
        chatHeaderMenuFlyout.Items.Add(endChatSessionMenuItem);
        // The proxy through this contact's device (friend-exit-proxy.md): «Подключение» on it.
        useContactProxyMenuItem = new()
        {
            Visibility = Visibility.Collapsed,
            Icon = new FontIcon { Glyph = "\uE774" },
        };
        Loc.Put(useContactProxyMenuItem, "Text", "Использовать прокси контакта");
        AutomationProperties.SetAutomationId(useContactProxyMenuItem, "UseContactProxyMenuItem");
        useContactProxyMenuItem.Click += (_, _) =>
        {
            if (currentChatHeaderSummary?.ContactCard?.Contact.ContactId is string contactId)
            {
                OpenProxySection(contactId);
            }
        };
        chatHeaderMenuFlyout.Items.Add(useContactProxyMenuItem);
        chatHeaderMenuFlyout.Items.Add(new MenuFlyoutSeparator());
        AddChatCleanupMenuItems();
        MenuFlyoutItem deleteChatContactMenuItem = new();
        Loc.Put(deleteChatContactMenuItem, "Text", "Забыть контакт");
        deleteChatContactMenuItem.Click += OnDeleteCurrentChatContactClicked;
        chatHeaderMenuFlyout.Items.Add(deleteChatContactMenuItem);

        MessagesListView.ItemsSource = messageItems;
        ChatsListView.ItemsSource = chatThreadItems;
        FilteredContactsListView.ItemsSource = filteredContactItems;
        SavedProfilesListView.ItemsSource = savedProfileItems;

        LoadUiState();

        Activated += OnActivated;
        // Teardown runs from Closing, NOT from Closed. Closed fires after the window is gone and
        // its dispatcher has stopped pumping, so anything in there that needs the UI thread —
        // and media teardown does, it has to unbind the swapchain and drop the preview bitmaps —
        // waits for a queue nobody drains any more. Pressing the X during a call left the media
        // stop half-finished and the process alive with the Rust runtime still running.
        AppWindow.Closing += OnAppWindowClosing;
        Closed += OnClosed;

        SetShellMode(AppShellMode.Booting);
        Loc.Put(QueueSummaryTextBlock, "Text", "Очередь сообщений недоступна.");
        Loc.Put(QueueDiagnosticsTextBlock, "Text", "Очередь сообщений недоступна.");
        SetActionStatus(string.Empty);
        ContactsStatusTextBlock.Text = string.Empty;
        ContactManagementStatusTextBlock.Text = string.Empty;
        Loc.Put(ChatIdentityTitleTextBlock, "Text", "Диалог");
        Loc.Put(ChatIdentitySubtitleTextBlock, "Text", "Выберите контакт слева или отправьте запрос.");
        Loc.Put(ChatConnectionStatusTextBlock, "Text", "Статус: диалог не выбран");
        ChatTrustWarningTextBlock.Text = string.Empty;
        ChatTrustWarningTextBlock.Visibility = Visibility.Collapsed;
        Loc.Put(LocalPrekeyBundleTextBox, "Text", "Сведения о ключах скрыты из обычного чата.");
        RemotePrekeyBundleTextBox.Text = string.Empty;
        Loc.Put(PrekeyBundleStatusTextBlock, "Text", "Статус: диалог не выбран");
        Loc.Put(ChatSecuritySummaryTextBlock, "Text", "Сведения о шифровании появятся после выбора или запуска диалога.");
        Loc.Put(SecurityDiagnosticsTextBlock, "Text", "Сводка безопасности для текущего диалога недоступна.");
        Loc.Put(SettingsProfileSummaryTextBlock, "Text", "Локальный профиль ещё не выбран.");
        Loc.Put(SettingsProfileEditorStatusTextBlock, "Text", "Публичное имя и аватар можно обновить после входа в профиль.");
        Loc.Put(SettingsPasswordSummaryTextBlock, "Text", "Пароль не задан.");
        Loc.Put(DiagnosticsPingStatusTextBlock, "Text", "Проверка ядра пока не запускалась.");
        SettingsExportStatusTextBlock.Text = string.Empty;
        Loc.Put(ImportAccountFileNameTextBlock, "Text", "Файл не выбран.");
        ImportAccountFileSummaryTextBlock.Text = string.Empty;
        Loc.Put(ImportAccountStatusTextBlock, "Text", "Выберите файл копии и введите фразу восстановления.");
        InitializeConnectionPrivacyPicker();
        InitializeTransportPolicyPicker();
        InitializeNetworkAdapterPicker();
        InitializeTlsServerNamePicker();
        InitializeTcpListenPortField();
        InitializeNetworkNodes();
        InitializePublicRelays();
        InitializePublishPlans();
        InitializeRendezvousProviders();
        RefreshDiscoverabilitySettings();
        InitializeCallVideoPreferencePickers();
        InitializeCameraPicker();
        InitializeAudioDevicePickers();
        InitializeThemePicker();
        InitializeBackgroundMode();
        InitializeTraceLogSetting();
        InitializeCongestionPicker();
        InitializeSettingsPages();
        InitializeUpdates();
        InitializeRelayOffer();
        ApplyPersistedCallVideoDevicePreferences();
        ApplyContactsWorkspaceMode(currentContactsWorkspaceMode);
        UpdateContactsFilterButtons();
        RefreshFilteredContactsList(allowFilterShiftForSelection: false);
        UpdateDraftAttachmentUi();
        UpdateCurrentPeerText();
        UpdateControlStates();
    }

    private async void OnActivated(object sender, WindowActivatedEventArgs args)
    {
        bool active = args.WindowActivationState != WindowActivationState.Deactivated;
        bool becameActive = active && !isWindowActive;
        bool changed = active != isWindowActive;
        isWindowActive = active;
        if (changed && windowState.Onboarding.ShellMode == AppShellMode.Authenticated)
        {
            UpdateCallSurfaces(); // the call window stands in for the window while it is not in front
        }

        GiveFocusOnActivation(becameActive);

        // Regained focus: we polled coarsely while unfocused, so catch the UI up immediately.
        if (becameActive && windowState.Onboarding.ShellMode == AppShellMode.Authenticated)
        {
            WakeAuthenticatedRefreshLoop(BackgroundRefreshDomain.All);
            // Back to the window: the chat open in it has now been seen.
            ReadChatOnScreen();
        }

        if (bootStarted)
        {
            return;
        }

        bootStarted = true;
        await BootAsync();
    }

    /// <summary>
    /// Started without a window (OMNI_START_HIDDEN, a test stand): the core boots now, as it would on
    /// the first activation — which never comes until someone opens the window.
    /// </summary>
    internal void BootWithoutWindow()
    {
        if (bootStarted)
        {
            return;
        }

        bootStarted = true;
        _ = BootAsync();
    }

    private async Task BootAsync()
    {
        StopAuthenticatedRefreshLoop();
        SetShellMode(AppShellMode.Booting);
        BootStatusTextBlock.Text = Loc.T("Инициализируем локальное ядро и проверяем профиль...");

        try
        {
            bool legacyDataPurged = false;
            while (true)
            {
                // A data folder from another machine: its key is sealed there, the phrase opens it here.
                if (await Task.Run(() => rustBridge.DatabaseNeedsRecoveryPhrase()))
                {
                    if (!await OpenDatabaseFromAnotherMachineAsync())
                    {
                        return;
                    }

                    continue;
                }

                var bootstrapSummary = await Task.Run(() => rustBridge.InspectDatabaseBootstrap());
                if (!bootstrapSummary.Supported)
                {
                    if (legacyDataPurged)
                    {
                        savedProfileItems.Clear();
                        windowState.Onboarding.LocalAccount = null;
                        windowState.Onboarding.LocalDevice = null;
                        windowState.Onboarding.ActiveProfileId = null;
                        windowState.Onboarding.SelectedProfileId = null;
                        windowState.Onboarding.PendingRecoveryPhraseV2 = null;
                        currentProfileLifecycleSummary = null;
                        currentProfileGateSummary = null;
                        currentProfileFootprintSummary = null;
                        currentPasswordProtectionSummary = null;
                        currentPasswordProtectionErrorText = null;
                        UpdateIdentityHeader();
                        ShowOnboardingStep(
                            OnboardingStep.Welcome,
                            string.IsNullOrWhiteSpace(bootstrapSummary.UnsupportedReason)
                                ? Loc.T("Старая локальная база данных не поддерживается.")
                                : bootstrapSummary.UnsupportedReason);
                        return;
                    }

                    BootStatusTextBlock.Text = Loc.T("Найдены устаревшие локальные данные. Удаляем их и запускаем приложение заново...");
                    await Task.Run(() => rustBridge.ResetLocalData());
                    legacyDataPurged = true;
                    continue;
                }

                await Task.Run(() => rustBridge.Init());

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
                    ShowOnboardingStep(
                        OnboardingStep.Welcome,
                        string.Empty);
                    return;
                }

                if (hasSavedProfiles && !hasSignedInProfile)
                {
                    ShowOnboardingStep(
                        OnboardingStep.ProfileChooser,
                        Loc.T("Выберите сохранённый профиль, чтобы сделать его активным."));
                    return;
                }

                EnterAuthenticatedShell(string.Empty);
                return;
            }
        }
        catch (Exception ex)
        {
            string userMessage = NormalizeUserError(ex);
            if (ShouldOfferDatabaseResetForInitFailure(userMessage))
            {
                ShowOnboardingStep(
                    OnboardingStep.BootRecovery,
                    Loc.F("Не удалось подготовить приложение: {0}", userMessage));
                return;
            }

            ShowOnboardingStep(
                OnboardingStep.Welcome,
                Loc.F("Не удалось подготовить приложение: {0}", userMessage));
        }
    }























































    private static void SynchronizeCollection<TItem>(
        ObservableCollection<TItem> target,
        IReadOnlyList<TItem> source,
        Func<TItem, string> keySelector)
    {
        Dictionary<string, int> sourceIndexes = new(StringComparer.Ordinal);
        foreach (TItem item in source)
        {
            string key = keySelector(item);
            if (!sourceIndexes.ContainsKey(key))
            {
                sourceIndexes[key] = sourceIndexes.Count;
            }
        }

        for (int index = target.Count - 1; index >= 0; index--)
        {
            string key = keySelector(target[index]);
            if (!sourceIndexes.ContainsKey(key))
            {
                target.RemoveAt(index);
            }
        }

        for (int index = 0; index < source.Count; index++)
        {
            TItem sourceItem = source[index];
            string sourceKey = keySelector(sourceItem);

            if (index >= target.Count)
            {
                target.Insert(index, sourceItem);
                continue;
            }

            string currentKey = keySelector(target[index]);
            if (!string.Equals(currentKey, sourceKey, StringComparison.Ordinal))
            {
                int existingIndex = -1;
                for (int searchIndex = index + 1; searchIndex < target.Count; searchIndex++)
                {
                    if (string.Equals(keySelector(target[searchIndex]), sourceKey, StringComparison.Ordinal))
                    {
                        existingIndex = searchIndex;
                        break;
                    }
                }

                if (existingIndex >= 0)
                {
                    target.Move(existingIndex, index);
                }
                else
                {
                    target.Insert(index, sourceItem);
                }
            }

            if (!EqualityComparer<TItem>.Default.Equals(target[index], sourceItem))
            {
                target[index] = sourceItem;
            }
        }

        while (target.Count > source.Count)
        {
            target.RemoveAt(target.Count - 1);
        }
    }




















    /// <summary>
    /// The X was pressed. Hold the window open just long enough to shut the media down while the
    /// dispatcher is still alive, then close for real.
    ///
    /// The wait is bounded: a native handle that refuses to let go (the audio capture stops and
    /// JOINS its worker thread) must not turn "close the app" into a window that never goes away.
    /// Past the deadline the process exits anyway — the OS reclaims what we failed to release.
    /// </summary>
    private void OnAppWindowClosing(AppWindow sender, AppWindowClosingEventArgs args)
    {
        if (shutdownComplete)
        {
            return;
        }

        if (!shutdownStarted && TryHideToBackground(args))
        {
            return;
        }

        args.Cancel = true;
        BeginShutdown();
    }

    private async Task ShutDownThenCloseAsync()
    {
        // The teardown itself can wait for the core for long: past this the process ends all the same.
        ExitProcessAfter(ShutdownTeardownMs, "teardown did not finish");

        try
        {
            StopAuthenticatedRefreshLoop();
            // Off this thread, like Dispose below: both wait for whatever the core is doing (a version of a
            // big project being saved), and the window would stand frozen for as long.
            await Task.Run(TryStopMeshOverlay);
            CancelTranscriptLoads();
            SaveUiState();
            DisposeTrayIcon();
            StopNotifications();
            StopOwnerCapture();
            DisposeRemoteControlBar();
            refreshCoordinator.Dispose();

            Task mediaStop = callVideoService.DisposeAsync().AsTask();
            if (await Task.WhenAny(mediaStop, Task.Delay(ShutdownGraceMs)) != mediaStop)
            {
                AppTrace.Write("app/shutdown", $"media stop did not finish in {ShutdownGraceMs}ms; closing anyway");
            }

            // The session is about to end: the system proxy must not keep pointing at a dead port.
            exitProxyTimer.Stop();
            await Task.Run(RestoreSystemProxyAtExit);
            await Task.Run(rustBridge.Dispose);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("app/shutdown", "teardown", ex);
        }

        await Task.Run(PutUpdateInPlace);
        AppTrace.Write("app/shutdown", "closing: done");
        shutdownComplete = true;
        try
        {
            Close();
        }
        catch (Exception ex)
        {
            // Worth recording rather than swallowing: the first version of this let the exception
            // escape into an unobserved task, and the window simply stayed open with the app
            // still responding — teardown finished, nothing closed, and nothing said why.
            AppTrace.WriteFailure("app/shutdown", "Close()", ex);
        }

        // Backstop, deliberately independent of the dispatcher and of Close() succeeding. The live
        // gate caught the window surviving a close during a call (C8, 2026-08-12): teardown
        // finished in 291 ms and the window stayed. By this point the app has released everything
        // it owns — media stopped, native sessions disposed, the Rust runtime shut down — so if
        // the window is still up after the grace period, the process ends. The user asked to
        // close the app; "the window would not go" is not a reason to keep running.
        ExitProcessAfter(ShutdownExitGraceMs, "window survived Close()");
    }

    private void OnClosed(object sender, WindowEventArgs args)
    {
        // Everything real happens in OnAppWindowClosing. This is the path for a close that never
        // went through it (a shutdown driven by the OS, say) — best effort, nothing awaited,
        // because by now the dispatcher no longer runs what we would await.
        if (shutdownComplete)
        {
            return;
        }

        AppTrace.Write("app/shutdown", "closed without a closing pass; best-effort teardown");
        try
        {
            RestoreSystemProxyAtExit();
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("app/shutdown", "restore system proxy", ex);
        }
        DisposeTrayIcon();
        DisposeRemoteControlBar();
        StopAuthenticatedRefreshLoop();
        TryStopMeshOverlay();
        rustBridge.Dispose();
    }
}
