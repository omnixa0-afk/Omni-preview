using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.ViewModels;

namespace Omni.Windows.App;

// The proxy through a contact's device (docs/architecture/friend-exit-proxy.md): the «Прокси»
// section, and the question «allow this session?» over whatever section is open.
public sealed partial class MainWindow
{
    // The questions are polled every 3 s while signed in: one cheap read of the core's registry.
    private readonly DispatcherTimer exitAskTimer = new() { Interval = TimeSpan.FromSeconds(3) };
    // The Windows system proxy follows the exit snapshot on its own timer, so closing the «Прокси»
    // section (or leaving it) cannot leave Windows pointed at a dead port.
    private readonly DispatcherTimer exitProxyTimer = new() { Interval = TimeSpan.FromSeconds(2) };
    private string? shownExitAsk;
    private bool readingExitAsks;
    private bool readingSystemProxy;
    // With the proxy off (the default) there is nothing to follow but the switch itself, and that is
    // a write in the database.
    private readonly RefreshDeadline exitProxyOffRefresh = new(TimeSpan.FromSeconds(2), TimeSpan.FromSeconds(10));
    // The Windows system proxy, owned by the window: restored at app start (crash recovery), followed
    // while signed in, restored at app exit. The «Прокси» section only shows; it does not touch the
    // registry. One worker; the latest wish wins.
    private SystemProxyFollower? systemProxy;
    // The proxy is turned on (Settings → «Для опытных»); off by default. Off — the «Прокси» item and
    // the contact menus' proxy items are hidden. Follows the snapshot on the 2 s timer.
    private bool proxyFeatureEnabled;
    private bool suppressProxyFeatureToggle;

    private void WireProxySection()
    {
        systemProxy = new SystemProxyFollower(
            new WindowsSystemProxy(rustBridge.AppDirectory),
            (step, ex) => AppTrace.WriteFailure("proxy/system", step, ex));
        // A previous run may have left the system proxy pointing at a port that is gone.
        systemProxy.Want(null, 0);
        ProxySectionHost.Attach(rustBridge);
        ProxySectionHost.Confirm = ConfirmInWindowAsync;
        ExitAskAllowButton.Click += (_, _) => AnswerShownExitAsk(true);
        ExitAskDeclineButton.Click += (_, _) => AnswerShownExitAsk(false);
        ExitAskBar.CloseButtonClick += (_, _) => AnswerShownExitAsk(false);
        exitAskTimer.Tick += (_, _) => _ = PollExitAsksAsync();
        exitAskTimer.Start();
        exitProxyTimer.Tick += (_, _) => _ = SyncSystemProxyAsync();
        exitProxyTimer.Start();
    }

    /// Follow the exit snapshot: connected with the toggle on → Apply; everything else → restore.
    /// Runs regardless of which section is open.
    private async Task SyncSystemProxyAsync()
    {
        if (readingSystemProxy || systemProxy is null)
        {
            return;
        }
        if (!rustBridge.IsInitialized || windowState.Onboarding.ShellMode != AppShellMode.Authenticated)
        {
            SyncSystemProxyState(null);
            ApplyProxyFeature(false);
            return;
        }
        ulong revision = DataRevision;
        if (!proxyFeatureEnabled && DateTimeOffset.UtcNow < exitProxyOffRefresh.DueAt(revision))
        {
            return;
        }
        exitProxyOffRefresh.Read(DateTimeOffset.UtcNow, revision);
        readingSystemProxy = true;
        try
        {
            ExitSnapshotRecord snapshot = await Task.Run(rustBridge.GetExitSnapshot);
            SyncSystemProxyState(snapshot);
            ApplyProxyFeature(snapshot.Enabled);
        }
        catch (Exception ex)
        {
            // A snapshot that cannot be read is "not connected": the proxy must not keep pointing at
            // a port that this app may already have closed.
            AppTrace.Write("proxy/system", $"snapshot failed: {ex.Message}");
            SyncSystemProxyState(null);
        }
        finally
        {
            readingSystemProxy = false;
        }
    }

    /// Follow the snapshot now: connected with the toggle on → point Windows at the local proxy;
    /// anything else (sign-out, lock, profile switch, snapshot error) → restore. Returns at once; the
    /// follower does the registry work off the UI thread, newest wish first.
    private void SyncSystemProxyState(ExitSnapshotRecord? snapshot)
    {
        if (snapshot?.Client is { State: "connected", SystemProxy: true, ProxyHost: { } host, ProxyPort: { } port })
        {
            systemProxy?.Want(host, port);
        }
        else
        {
            systemProxy?.Want(null, 0);
        }
    }

    /// Show or hide what leads to the proxy.
    private void ApplyProxyFeature(bool enabled)
    {
        if (proxyFeatureEnabled == enabled && ProxyNavigationItem.Visibility == (enabled ? Visibility.Visible : Visibility.Collapsed))
        {
            return;
        }
        proxyFeatureEnabled = enabled;
        Visibility shown = enabled ? Visibility.Visible : Visibility.Collapsed;
        ProxyNavigationItem.Visibility = shown;
        useContactProxyMenuItem.Visibility = shown;
    }

    /// Settings → «Для опытных»: the switch shows what the core has.
    private void RefreshProxyFeatureToggle()
    {
        bool on = rustBridge.GetExitSnapshot().Enabled;
        suppressProxyFeatureToggle = true;
        try
        {
            SettingsProxyFeatureToggle.IsOn = on;
        }
        finally
        {
            suppressProxyFeatureToggle = false;
        }
        ApplyProxyFeature(on);
    }

    private async void OnProxyFeatureToggled(object sender, RoutedEventArgs e)
    {
        if (suppressProxyFeatureToggle)
        {
            return;
        }
        bool on = SettingsProxyFeatureToggle.IsOn;
        try
        {
            ExitSnapshotRecord snapshot = await Task.Run(() => rustBridge.SetProxyEnabled(on));
            ApplyProxyFeature(snapshot.Enabled);
            SyncSystemProxyState(snapshot);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("proxy/feature", "switch", ex);
            suppressProxyFeatureToggle = true;
            SettingsProxyFeatureToggle.IsOn = !on;
            suppressProxyFeatureToggle = false;
        }
    }

    /// The app is closing: stop following the exit and restore the system proxy, once and for good,
    /// after whatever the follower is doing now. Call off the UI thread.
    private void RestoreSystemProxyAtExit()
    {
        if (systemProxy is { } follower && !follower.CloseAndRestore(TimeSpan.FromSeconds(3)))
        {
            AppTrace.Write("proxy/system", "restore at exit still waiting for a running step; it restores when that ends");
        }
    }

    /// Open «Прокси» — on `contactId`'s device when given (the contact card's item).
    private void OpenProxySection(string? contactId)
    {
        AuthenticatedNavigationView.SelectedItem = ProxyNavigationItem;
        ProxySectionHost.Activate(contactId);
    }

    private async Task PollExitAsksAsync()
    {
        if (readingExitAsks || !rustBridge.IsInitialized || windowState.Onboarding.ShellMode != AppShellMode.Authenticated)
        {
            return;
        }
        readingExitAsks = true;
        try
        {
            List<ExitAskRecord> asks = await Task.Run(rustBridge.GetExitAsks);
            ExitAskRecord? first = asks.FirstOrDefault();
            shownExitAsk = first?.SessionIdHex;
            ExitAskBar.IsOpen = first is not null;
            if (first is not null)
            {
                ExitAskBar.Title = Loc.T("Разрешить выход в интернет?");
                ExitAskBar.Message = Features.Proxy.ProxySectionControl.DeviceTitle(first.OwnerName, first.DeviceLabel);
            }
        }
        catch (Exception ex)
        {
            AppTrace.Write("proxy/asks", $"read failed: {ex.Message}");
        }
        finally
        {
            readingExitAsks = false;
        }
    }

    private void AnswerShownExitAsk(bool accept)
    {
        string? ask = shownExitAsk;
        ExitAskBar.IsOpen = false;
        shownExitAsk = null;
        if (ask is null)
        {
            return;
        }
        _ = Task.Run(() =>
        {
            try
            {
                rustBridge.AnswerExitAsk(ask, accept);
            }
            catch (Exception ex)
            {
                AppTrace.Write("proxy/asks", $"answer failed: {ex.Message}");
            }
        });
    }

    private async Task<bool> ConfirmInWindowAsync(string title, string text, string primary)
    {
        ContentDialog confirm = new()
        {
            XamlRoot = Content.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
            Title = title,
            Content = text,
            PrimaryButtonText = primary,
            CloseButtonText = Loc.T("Отмена"),
            DefaultButton = ContentDialogButton.Close,
        };
        return await confirm.ShowAsync() == ContentDialogResult.Primary;
    }
}
