using System.Runtime.InteropServices;
using System.Text.Json.Nodes;
using System.Threading.Tasks;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// New releases (docs/decisions/updates-from-github.md). By default Omni only says there is one: a quiet
// item on the rail, nothing fetched until it is agreed to. «Ставить самому» fetches it and puts it in
// place when nobody is held up by that: as Omni is left, or while its window is hidden and the computer idle.
public sealed partial class MainWindow
{
    private const string UpdateModeKey = "update_mode";
    private const string UpdateCheckedAtKey = "update_checked_at";
    /// <summary>The release last found: asked about again on the next start, not a day later.</summary>
    private const string UpdateFoundKey = "update_found";
    private const string UpdateSkippedKey = "update_skipped";
    private const string UpdateInstalledKey = "update_installed";
    private const string UpdateNotesKey = "update_notes";

    /// <summary>Connecting comes first after a start.</summary>
    private static readonly TimeSpan UpdateTick = TimeSpan.FromMinutes(5);
    private static readonly TimeSpan UpdateCheckEvery = TimeSpan.FromDays(1);
    private static readonly TimeSpan UpdateIdleBefore = TimeSpan.FromMinutes(15);
    private static readonly TimeSpan OldVersionKeptFor = TimeSpan.FromMinutes(1);

    private enum UpdateStage
    {
        Idle,
        Checking,
        Fetching,
        /// <summary>Agreed to and here; a call goes on.</summary>
        AfterCall,
        /// <summary>«Ставить самому»: here, waits for its moment.</summary>
        Ready,
    }

    private readonly Lock updateSwap = new();
    private DispatcherQueueTimer? updateTimer;
    private string updateMode = "ask";
    private UpdateStage updateStage;
    private UpdateOffer? updateOffer;
    private string updateStatus = string.Empty;
    private (string Version, string Notes)? updateInstalled;
    private bool updateStopped;
    private bool suppressUpdateMode;
    private StackPanel? updateFlyoutPanel;
    private ProgressBar? updateProgress;
    // Read by the last step of the shutdown, on whichever thread it runs.
    private volatile UpdateOffer? updateAtExit;
    private volatile bool updateRestarts;
    private volatile bool updateRestartsHidden;

    private void InitializeUpdates()
    {
        JsonObject kept = ReadDevicePreferencesDocument();
        updateMode = KeptText(kept, UpdateModeKey) is "auto" or "off" ? KeptText(kept, UpdateModeKey)! : "ask";
        if (KeptText(kept, UpdateInstalledKey) is { } installed)
        {
            if (installed == AppUpdate.CurrentVersion)
            {
                updateInstalled = (installed, KeptText(kept, UpdateNotesKey) ?? string.Empty);
            }
            else
            {
                ForgetInstalledUpdate(); // it did not take
            }
        }

        if (AppUpdate.OwnFile is { } exe && File.Exists(AppUpdate.OldFile(exe)))
        {
            // This version has run a while: the one before it is not needed to come back to.
            _ = Task.Delay(OldVersionKeptFor).ContinueWith(_ => AppUpdate.RemoveLeftovers(exe, downloaded: false), TaskScheduler.Default);
        }

        UpdateNavigationItem.Click += (_, _) => ShowUpdateFlyout();
        SettingsUpdateButton.Click += (_, _) => OnSettingsUpdateClicked();
        SettingsUpdateModeComboBox.SelectionChanged += OnUpdateModeChanged;
        Loc.Changed += RenderUpdate;
        updateTimer = DispatcherQueue.CreateTimer();
        updateTimer.Interval = UpdateTick;
        updateTimer.Tick += (_, _) => OnUpdateTick();
        updateTimer.Start();
        RenderUpdate();
    }

    private static string? KeptText(JsonObject kept, string key)
        => kept[key] is JsonValue value && value.TryGetValue(out string? text) ? text : null;

    private void OnUpdateTick()
    {
        if (updateMode == "off" || shutdownStarted || updateStage is not (UpdateStage.Idle or UpdateStage.Ready))
        {
            return;
        }

        if (updateStage == UpdateStage.Ready && MayRestartUnseen())
        {
            InstallUpdate(hidden: true);
            return;
        }

        JsonObject kept = ReadDevicePreferencesDocument();
        long since = DateTimeOffset.UtcNow.ToUnixTimeSeconds() - (kept[UpdateCheckedAtKey] is JsonValue at && at.TryGetValue(out long seconds) ? seconds : 0);
        bool known = updateOffer is null && AppUpdate.IsNewer(KeptText(kept, UpdateFoundKey), AppUpdate.CurrentVersion);
        // A clock set back must not stop the checks for good.
        if (known || since < 0 || since >= UpdateCheckEvery.TotalSeconds)
        {
            _ = CheckForUpdateAsync(asked: false);
        }
        else if (updateMode == "auto" && updateOffer is not null && updateStage == UpdateStage.Idle)
        {
            _ = FetchUpdateAsync(asked: false);
        }
    }

    private async Task CheckForUpdateAsync(bool asked)
    {
        if (updateStage != UpdateStage.Idle && updateStage != UpdateStage.Ready)
        {
            return;
        }

        UpdateStage before = updateStage;
        updateStage = UpdateStage.Checking;
        updateStatus = string.Empty;
        RenderUpdate();
        try
        {
            UpdateOffer? found = await Task.Run(rustBridge.CheckForUpdate);
            // A still newer one than the file that is here: that file is not it.
            updateStage = before == UpdateStage.Ready && found?.Version == updateOffer?.Version ? before : UpdateStage.Idle;
            updateOffer = found;
            updateStatus = found is null ? Loc.T("Установлена последняя версия.") : string.Empty;
            SaveDevicePreferences(document =>
            {
                document[UpdateCheckedAtKey] = DateTimeOffset.UtcNow.ToUnixTimeSeconds();
                document[UpdateFoundKey] = found?.Version;
            });
            AppTrace.Write("app/update", found is null ? "none newer" : $"{found.Version} is out, {found.Size} bytes");
        }
        catch (Exception ex)
        {
            updateStage = before;
            updateStatus = asked ? Loc.T("Не удалось проверить. Попробуйте позже.") : string.Empty;
            AppTrace.WriteFailure("app/update", "check", ex);
        }

        RenderUpdate();
        if (updateMode == "auto" && updateStage == UpdateStage.Idle && updateOffer is not null)
        {
            await FetchUpdateAsync(asked: false);
        }
    }

    /// <summary>The program can be replaced here; otherwise the person is given the release's page.</summary>
    private static readonly bool CanInstallUpdates = AppUpdate.OwnFile is { } exe && AppUpdate.CanReplace(exe);

    private async Task FetchUpdateAsync(bool asked)
    {
        if (updateOffer is not { } offer || updateStage is not (UpdateStage.Idle or UpdateStage.Ready))
        {
            return;
        }

        if (!CanInstallUpdates)
        {
            if (asked)
            {
                await global::Windows.System.Launcher.LaunchUriAsync(new Uri(AppUpdate.ReleasesPage));
            }

            return;
        }

        if (!asked && LinkCostProbe.Read() == LinkCostProbe.Metered)
        {
            return;
        }

        updateStage = UpdateStage.Fetching;
        updateStopped = false;
        updateStatus = string.Empty;
        RenderUpdate();
        DispatcherQueueTimer progress = DispatcherQueue.CreateTimer();
        progress.Interval = TimeSpan.FromMilliseconds(500);
        progress.Tick += (_, _) => ShowUpdateProgress(offer);
        progress.Start();
        try
        {
            string file = AppUpdate.NewFile(AppUpdate.OwnFile!);
            await Task.Run(() => rustBridge.FetchUpdate(file));
            updateStage = UpdateStage.Ready;
            AppTrace.Write("app/update", $"{offer.Version} is here");
        }
        catch (Exception ex)
        {
            updateStage = UpdateStage.Idle;
            updateStatus = updateStopped || !asked ? string.Empty : Loc.T("Не удалось скачать. Попробуйте ещё раз.");
            AppTrace.WriteFailure("app/update", "fetch", ex);
        }
        finally
        {
            progress.Stop();
        }

        if (asked && updateStage == UpdateStage.Ready)
        {
            await InstallWhenFreeAsync();
        }

        RenderUpdate();
    }

    private async Task InstallWhenFreeAsync()
    {
        while (IsInCall() && !shutdownStarted)
        {
            if (updateStage != UpdateStage.AfterCall)
            {
                updateStage = UpdateStage.AfterCall;
                RenderUpdate();
            }

            await Task.Delay(TimeSpan.FromSeconds(3));
        }

        InstallUpdate(hidden: false);
    }

    private bool IsInCall()
        => (currentCallInboxSnapshot?.CurrentCall is { } call && CallOverlayPresenter.IsLiveCallState(call))
            || lastGroupCalls.Any(call => call.Joined);

    private bool HasUnsent()
        => chatTexts.HasUnsent(MessageInputTextBox.Text) || chatDraft.Files.Count > 0 || GroupConversation.HasUnsent;

    /// <summary>Nobody sees Omni go and come back, and it comes back whole: no password to type, no line lost.</summary>
    private bool MayRestartUnseen()
        => runInBackground
            && !AppWindow.IsVisible
            && !IsInCall()
            && !HasUnsent()
            && currentPasswordProtectionSummary?.Enabled != true
            && IdleFor() >= UpdateIdleBefore;

    private void InstallUpdate(bool hidden)
    {
        if (updateOffer is null || shutdownStarted)
        {
            return;
        }

        AppTrace.Write("app/update", $"restarting into {updateOffer.Version}, hidden={hidden}");
        updateRestarts = true;
        updateRestartsHidden = hidden;
        updateAtExit = updateOffer;
        BeginShutdown();
    }

    /// <summary>Leaving Omni is as good a moment as any for a file that is here already.</summary>
    private void TakeUpdateAlongAtExit()
    {
        if (updateMode == "auto" && updateStage == UpdateStage.Ready)
        {
            updateAtExit ??= updateOffer;
        }
    }

    /// <summary>The last step of the shutdown, on whichever thread it runs.</summary>
    private void PutUpdateInPlace()
    {
        lock (updateSwap)
        {
            if (updateAtExit is not { } offer || AppUpdate.OwnFile is not { } exe)
            {
                return;
            }

            updateAtExit = null;
            bool swapped = false;
            try
            {
                rustBridge.CheckUpdateFile(AppUpdate.NewFile(exe)); // checked once more, right before it is used
                SaveDevicePreferences(document =>
                {
                    document[UpdateInstalledKey] = offer.Version; // forgotten on the next start if it did not take
                    document[UpdateNotesKey] = offer.Notes;
                });
                AppUpdate.Swap(exe);
                swapped = true;
                AppTrace.Write("app/update", $"{offer.Version} is in place");
            }
            catch (Exception ex)
            {
                AppTrace.WriteFailure("app/update", "replace", ex);
            }

            if (!updateRestarts)
            {
                return;
            }

            try
            {
                StartNext(exe);
            }
            catch (Exception ex)
            {
                AppTrace.WriteFailure("app/update", "start", ex);
                if (swapped)
                {
                    AppUpdate.SwapBack(exe);
                    StartNext(exe);
                }
            }
        }
    }

    private void StartNext(string exe)
    {
        System.Diagnostics.ProcessStartInfo start = new()
        {
            FileName = exe,
            UseShellExecute = false,
            WorkingDirectory = Environment.CurrentDirectory,
        };
        foreach (string argument in AppUpdate.ArgumentsForNext(Environment.GetCommandLineArgs()[1..], Environment.ProcessId, updateRestartsHidden))
        {
            start.ArgumentList.Add(argument);
        }

        System.Diagnostics.Process.Start(start)?.Dispose();
    }

    // --- what is seen --------------------------------------------------------------------------------

    /// <summary>The rail's item, its flyout and the line in the settings, from the state above.</summary>
    private void RenderUpdate()
    {
        bool offered = updateOffer is not null
            && (updateMode == "ask" || (updateMode == "auto" && !CanInstallUpdates))
            && (updateStage is UpdateStage.Fetching or UpdateStage.AfterCall
                || updateOffer.Version != KeptText(ReadDevicePreferencesDocument(), UpdateSkippedKey));
        UpdateNavigationItem.Visibility = offered || updateInstalled is not null ? Visibility.Visible : Visibility.Collapsed;
        UpdateNavigationItem.Label = offered ? Loc.T("Обновить") : Loc.T("Обновлено");
        UpdateNavigationIcon.Glyph = offered ? "\uE896" : "\uE930";

        SettingsUpdateVersionTextBlock.Text = Loc.F("Сейчас: {0}", AppUpdate.CurrentVersion);
        SettingsUpdateStatusTextBlock.Text = UpdateStatusText();
        SettingsUpdateStatusTextBlock.Visibility = SettingsUpdateStatusTextBlock.Text.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        SettingsUpdateButton.Content = updateOffer is null ? Loc.T("Проверить") : UpdateButtonText();
        SettingsUpdateButton.IsEnabled = updateStage is UpdateStage.Idle or UpdateStage.Ready;
        suppressUpdateMode = true;
        SettingsUpdateModeComboBox.SelectedItem = SettingsUpdateModeComboBox.Items.OfType<ComboBoxItem>().First(item => (string)item.Tag == updateMode);
        suppressUpdateMode = false;

        if (updateFlyoutPanel is not null)
        {
            FillUpdateFlyout(updateFlyoutPanel);
        }
    }

    private string UpdateStatusText() => updateStage switch
    {
        UpdateStage.Checking => Loc.T("Проверяю…"),
        UpdateStage.Fetching => Loc.F("Скачивается версия {0}.", updateOffer!.Version),
        UpdateStage.AfterCall => Loc.T("Обновится, когда закончится звонок."),
        UpdateStage.Ready => Loc.F("Версия {0} скачана. Установится, когда вы выйдете из Omni.", updateOffer!.Version),
        _ when updateStatus.Length > 0 => updateStatus,
        _ => updateOffer is null ? string.Empty : Loc.F("Доступна версия {0}.", updateOffer.Version),
    };

    private static string UpdateButtonText() => CanInstallUpdates ? Loc.T("Обновить Omni") : Loc.T("Открыть страницу");

    private void ShowUpdateFlyout()
    {
        updateFlyoutPanel = new StackPanel { Width = 300, Spacing = 10 };
        FillUpdateFlyout(updateFlyoutPanel);
        Flyout flyout = new() { Content = updateFlyoutPanel, Placement = Microsoft.UI.Xaml.Controls.Primitives.FlyoutPlacementMode.RightEdgeAlignedBottom };
        bool readInstalled = updateInstalled is not null && updateOffer is null;
        flyout.Closed += (_, _) =>
        {
            updateFlyoutPanel = null;
            updateProgress = null;
            if (readInstalled)
            {
                ForgetInstalledUpdate();
                RenderUpdate();
            }
        };
        flyout.ShowAt(UpdateNavigationItem);
    }

    private void FillUpdateFlyout(StackPanel panel)
    {
        panel.Children.Clear();
        updateProgress = null;
        void Line(string text, bool title = false, double opacity = 1)
        {
            if (text.Length > 0)
            {
                panel.Children.Add(new TextBlock
                {
                    Text = text,
                    TextWrapping = TextWrapping.WrapWholeWords,
                    Opacity = opacity,
                    FontWeight = title ? Microsoft.UI.Text.FontWeights.SemiBold : Microsoft.UI.Text.FontWeights.Normal,
                });
            }
        }

        if (updateOffer is not { } offer)
        {
            if (updateInstalled is { } installed)
            {
                Line(Loc.F("Omni обновлён до {0}", installed.Version), title: true);
                Line(installed.Notes);
            }

            return;
        }

        Line(Loc.F("Доступна версия {0}", offer.Version), title: true);
        Line(offer.Notes);
        if (updateStage == UpdateStage.Fetching)
        {
            updateProgress = new ProgressBar { Maximum = offer.Size };
            Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(updateProgress, Loc.F("Скачивается версия {0}.", offer.Version));
            panel.Children.Add(updateProgress);
            ShowUpdateProgress(offer);
            Button stop = new() { Content = Loc.T("Отмена") };
            stop.Click += (_, _) =>
            {
                updateStopped = true;
                NativeMethods.omni_update_stop();
            };
            panel.Children.Add(stop);
            return;
        }

        if (updateStage == UpdateStage.AfterCall)
        {
            Line(UpdateStatusText(), opacity: 0.7);
            return;
        }

        Line(updateStatus, opacity: 0.7);
        bool installs = CanInstallUpdates;
        if (installs)
        {
            Line(HasUnsent()
                ? Loc.T("Omni перезапустится. Недописанные сообщения не сохранятся.")
                : Loc.F("{0}. Omni перезапустится.", MainWindowPresentation.FormatFileSize(offer.Size)), opacity: 0.7);
        }

        Button update = new() { Content = UpdateButtonText(), Style = (Style)Application.Current.Resources["AccentPrimaryButtonStyle"] };
        update.Click += (_, _) => _ = FetchUpdateAsync(asked: true);
        Button later = new() { Content = Loc.T("Пропустить") };
        ToolTipService.SetToolTip(later, Loc.T("Останется в настройках, на странице «Общие»."));
        later.Click += (_, _) =>
        {
            SaveDevicePreferences(document => document[UpdateSkippedKey] = offer.Version);
            RenderUpdate();
        };
        panel.Children.Add(new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { update, later } });
    }

    private void ShowUpdateProgress(UpdateOffer offer)
    {
        if (updateProgress is not null)
        {
            updateProgress.Value = Math.Min((double)NativeMethods.omni_update_progress(), offer.Size);
        }
    }

    private void ForgetInstalledUpdate()
    {
        updateInstalled = null;
        SaveDevicePreferences(document =>
        {
            document.Remove(UpdateInstalledKey);
            document.Remove(UpdateNotesKey);
        });
    }

    private void OnSettingsUpdateClicked()
        => _ = updateOffer is null ? CheckForUpdateAsync(asked: true) : FetchUpdateAsync(asked: true);

    private void OnUpdateModeChanged(object sender, SelectionChangedEventArgs e)
    {
        if (suppressUpdateMode || SettingsUpdateModeComboBox.SelectedItem is not ComboBoxItem { Tag: string chosen } || chosen == updateMode)
        {
            return;
        }

        updateMode = chosen;
        if (chosen != "auto" && updateStage == UpdateStage.Ready)
        {
            updateStage = UpdateStage.Idle; // the file stays, and is put in place once agreed to
        }

        SaveDevicePreferences(document => document[UpdateModeKey] = chosen);
        RenderUpdate();
        if (chosen == "auto")
        {
            _ = updateOffer is null ? CheckForUpdateAsync(asked: false) : FetchUpdateAsync(asked: false);
        }
    }

    private static TimeSpan IdleFor()
    {
        LastInput last = new() { Size = (uint)Marshal.SizeOf<LastInput>() };
        return GetLastInputInfo(ref last) ? TimeSpan.FromMilliseconds(unchecked((uint)Environment.TickCount - last.TickCount)) : TimeSpan.Zero;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct LastInput
    {
        public uint Size;
        public uint TickCount;
    }

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetLastInputInfo(ref LastInput last);
}
