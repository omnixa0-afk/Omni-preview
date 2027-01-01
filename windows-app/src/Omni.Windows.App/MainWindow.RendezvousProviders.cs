using System;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Shapes;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// «Как вас находят» (Settings → "Сеть и обнаружение" group): the couriers — public pub/sub brokers (ntfy,
// Nostr relays) and the BitTorrent DHT — through which devices and contacts meet when there is no direct
// link. Distinct from relays (transport entry points). Each courier is "post and look", "only look" or
// "off" (a default one is turned off rather than removed; one the user or an invite added can be
// removed); each row says who sees what and what the courier did last. Mainline is one of the rows; its
// extra settings (entry node, segment bootstrap) sit below the list. See
// docs/decisions/courier-metadata-and-quota.md (step 6), global-identity-discovery.md.
public sealed partial class MainWindow
{
    private bool rendezvousProvidersAddWired;
    private bool dhtRendezvousToggleWired;
    private bool suppressDhtEntryNodeToggle;
    private bool suppressProviderModeChange;

    // What moves in each courier row, by courier id — refreshed in place by the live poll, so a row (and
    // its mode box) is not rebuilt under the user's hand every few seconds.
    private readonly System.Collections.Generic.Dictionary<long, (Ellipse Dot, TextBlock Line, ComboBox Mode)> providerStatusLines = new();
    private System.Collections.Generic.IReadOnlyList<Core.RendezvousProviderDto> shownProviders = [];
    private RustBridge.DhtRendezvousStatus? shownDhtStatus;

    // Live DHT-status poll: runs only while the page showing it is on screen (started/stopped in
    // MainWindow.SettingsPages.cs). Each tick reads dht_rendezvous_status OFF the UI thread
    // (a stuck helper must not freeze the poll) and updates the swarm-connection indicator.
    private Microsoft.UI.Dispatching.DispatcherQueueTimer? dhtStatusPollTimer;
    private bool dhtPollInFlight;

    private StackPanel SettingsProvidersListPanel =>
        ResolveSectionElement<StackPanel>(SettingsSectionHost, nameof(SettingsProvidersListPanel));

    private Ellipse SettingsProvidersDot =>
        ResolveSectionElement<Ellipse>(SettingsSectionHost, nameof(SettingsProvidersDot));

    private TextBlock SettingsProvidersTitleTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsProvidersTitleTextBlock));

    private TextBlock SettingsProvidersDetailTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsProvidersDetailTextBlock));

    private Expander SettingsProvidersExpander =>
        ResolveSectionElement<Expander>(SettingsSectionHost, nameof(SettingsProvidersExpander));

    private ToggleSwitch SettingsDhtEntryNodeToggle =>
        ResolveSectionElement<ToggleSwitch>(SettingsSectionHost, nameof(SettingsDhtEntryNodeToggle));

    private TextBlock SettingsDhtEntryNodeStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsDhtEntryNodeStatusTextBlock));

    private StackPanel SettingsDhtEntryNodeAddressPanel =>
        ResolveSectionElement<StackPanel>(SettingsSectionHost, nameof(SettingsDhtEntryNodeAddressPanel));

    private TextBlock SettingsDhtEntryNodeAddressTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsDhtEntryNodeAddressTextBlock));

    private Button SettingsCopyDhtEntryNodeButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsCopyDhtEntryNodeButton));

    private TextBlock SettingsRendezvousSegmentStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsRendezvousSegmentStatusTextBlock));

    private TextBlock SettingsSegmentLocalStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsSegmentLocalStatusTextBlock));

    private StackPanel SettingsDhtBootstrapListPanel =>
        ResolveSectionElement<StackPanel>(SettingsSectionHost, nameof(SettingsDhtBootstrapListPanel));

    private TextBox SettingsDhtBootstrapAddressTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsDhtBootstrapAddressTextBox));

    private Button SettingsAddDhtBootstrapButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsAddDhtBootstrapButton));

    private TextBlock SettingsDhtBootstrapStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsDhtBootstrapStatusTextBlock));

    private Button SettingsExportDhtBootstrapBundleButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsExportDhtBootstrapBundleButton));

    private Button SettingsImportDhtBootstrapBundleButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsImportDhtBootstrapBundleButton));

    private TextBox SettingsDhtBootstrapBundleTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsDhtBootstrapBundleTextBox));

    private TextBlock SettingsDhtBootstrapBundleStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsDhtBootstrapBundleStatusTextBlock));

    private TextBox SettingsProviderUrlTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsProviderUrlTextBox));

    private Button SettingsAddProviderButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsAddProviderButton));

    private TextBlock SettingsProvidersStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsProvidersStatusTextBlock));

    private void InitializeRendezvousProviders()
    {
        if (!rendezvousProvidersAddWired)
        {
            SettingsAddProviderButton.Click += OnAddRendezvousProviderClicked;
            Features.Shared.SettingRow.HideWhenEmpty(SettingsProvidersStatusTextBlock);
            rendezvousProvidersAddWired = true;
        }

        if (!dhtRendezvousToggleWired)
        {
            SettingsDhtEntryNodeToggle.Toggled += OnDhtEntryNodeToggled;
            SettingsCopyDhtEntryNodeButton.Click += OnCopyDhtEntryNodeClicked;
            SettingsAddDhtBootstrapButton.Click += OnAddDhtBootstrapClicked;
            SettingsExportDhtBootstrapBundleButton.Click += OnExportDhtBootstrapBundleClicked;
            SettingsImportDhtBootstrapBundleButton.Click += OnImportDhtBootstrapBundleClicked;
            dhtRendezvousToggleWired = true;
        }

        // This initializer runs once (post-sign-in), often before the Rust core handle is ready, so the
        // first read fails and the card shows its cold-load fallback. The pages re-read when shown
        // (MainWindow.SettingsPages.cs): by then the core is warm.
        RefreshRendezvousProviders();
        RefreshDhtBootstrap();
        RefreshDhtEntryNode();
    }

    // Whether the DHT helper can actually LAUNCH — either a sibling omni-dht-helper.exe ships next to
    // this build (multi-file / folder layout), OR this exe can self-exec it (single-file build, where
    // there is no sibling but Core/HelperMode routes `--run-helper dht` into the courier code; the Rust
    // spawn side takes the same path via app_rendezvous.rs::helper_launch). Checking only for the file
    // lied on single-file — it reported "rebuild the app" while self-exec would launch the leg fine.
    private static bool DhtHelperLaunchable() =>
        File.Exists(System.IO.Path.Combine(AppContext.BaseDirectory, "omni-dht-helper.exe")) ||
        Core.HelperMode.SelfExecSupported;

    // Entry-node (server) role: show the toggle state + the public entry address to share. Applies on
    // the next per-profile rendezvous spawn (like the DHT toggle), so the address appears after the
    // engine (re)starts as an entry node.
    private void RefreshDhtEntryNode()
    {
        try
        {
            bool enabled = rustBridge.GetDhtEntryNodeEnabled();
            suppressDhtEntryNodeToggle = true;
            SettingsDhtEntryNodeToggle.IsOn = enabled;
            suppressDhtEntryNodeToggle = false;

            string endpoint = enabled ? rustBridge.GetDhtEntryNodeEndpoint() : string.Empty;
            bool hasEndpoint = !string.IsNullOrWhiteSpace(endpoint);
            SettingsDhtEntryNodeAddressPanel.Visibility =
                hasEndpoint ? Visibility.Visible : Visibility.Collapsed;
            if (hasEndpoint)
            {
                SettingsDhtEntryNodeAddressTextBlock.Text = endpoint;
            }

            if (!enabled)
            {
                SettingsDhtEntryNodeStatusTextBlock.Text = string.Empty;
            }
            else if (TryGetDhtStatus() is { Enabled: false })
            {
                SettingsDhtEntryNodeStatusTextBlock.Text =
                    Loc.T("Включите Mainline на странице «Связь» — без него точка входа не работает.");
            }
            else if (!DhtHelperLaunchable())
            {
                SettingsDhtEntryNodeStatusTextBlock.Text =
                    Loc.T("DHT-хелпер недоступен (ни рядом файлом, ни через self-exec) — точка входа не поднимется.");
            }
            else if (hasEndpoint)
            {
                SettingsDhtEntryNodeStatusTextBlock.Text =
                    Loc.T("Ваш узел — точка входа сегмента. Адрес ниже раздайте; после перезапуска порт может смениться.");
            }
            else
            {
                SettingsDhtEntryNodeStatusTextBlock.Text =
                    Loc.T("Поднимаем точку входа — адрес появится через несколько секунд. Если не появится, роутер не пробросил порт (UPnP выключен или провайдерская сеть).");
            }
        }
        catch (Exception)
        {
            // Core not readable yet (pre-sign-in); leave as-is.
        }
    }

    private void OnDhtEntryNodeToggled(object sender, RoutedEventArgs e)
    {
        if (suppressDhtEntryNodeToggle)
        {
            return;
        }

        try
        {
            rustBridge.SetDhtEntryNodeEnabled(SettingsDhtEntryNodeToggle.IsOn);
        }
        catch (Exception ex)
        {
            SettingsDhtEntryNodeStatusTextBlock.Text = Loc.F("Не удалось изменить: {0}", ex.Message);
            suppressDhtEntryNodeToggle = true;
            SettingsDhtEntryNodeToggle.IsOn = !SettingsDhtEntryNodeToggle.IsOn;
            suppressDhtEntryNodeToggle = false;
            return;
        }

        RefreshDhtEntryNode();
        ApplyDhtToggleImmediately(); // respawn so the entry-node engine (re)starts now, not on next dial
    }

    private void OnCopyDhtEntryNodeClicked(object sender, RoutedEventArgs e)
    {
        string endpoint = (SettingsDhtEntryNodeAddressTextBlock.Text ?? string.Empty).Trim();
        if (endpoint.Length == 0)
        {
            return;
        }

        SettingsDhtEntryNodeStatusTextBlock.Text = Features.Shared.ClipboardText.Set(endpoint)
            ? Loc.T("Адрес скопирован — друг добавит его у себя в «Узлы входа в рой».")
            : Features.Shared.ClipboardText.Busy;
    }

    private void RefreshDhtBootstrap()
    {
        StackPanel list = SettingsDhtBootstrapListPanel;
        list.Children.Clear();

        System.Collections.Generic.IReadOnlyList<string> nodes;
        try
        {
            nodes = rustBridge.GetDhtBootstrapNodes();
        }
        catch (Exception)
        {
            return;
        }

        if (nodes.Count == 0)
        {
            list.Children.Add(new TextBlock
            {
                Text = Loc.T("Список пуст — DHT входит в рой через глобальные роутеры (недоступны в изолированном сегменте)."),
                Style = (Style)Application.Current.Resources["SettingCaptionTextStyle"],
                TextWrapping = TextWrapping.WrapWholeWords,
            });
            return;
        }

        foreach (string node in nodes)
        {
            list.Children.Add(BuildDhtBootstrapRow(node));
        }
    }

    private Border BuildDhtBootstrapRow(string address)
    {
        var grid = new Grid { ColumnSpacing = 12 };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

        var label = new TextBlock
        {
            Text = address,
            VerticalAlignment = VerticalAlignment.Center,
            FontFamily = new Microsoft.UI.Xaml.Media.FontFamily("Consolas"),
        };
        Grid.SetColumn(label, 0);
        grid.Children.Add(label);

        var remove = new Button { Content = Loc.T("Удалить"), VerticalAlignment = VerticalAlignment.Center };
        remove.Click += (_, _) => RemoveDhtBootstrapNode(address);
        Grid.SetColumn(remove, 1);
        grid.Children.Add(remove);

        return new Border
        {
            Style = (Style)Application.Current.Resources["SettingListRowStyle"],
            Child = grid,
        };
    }

    private void OnAddDhtBootstrapClicked(object sender, RoutedEventArgs e)
    {
        string addr = (SettingsDhtBootstrapAddressTextBox.Text ?? string.Empty).Trim();
        if (addr.Length == 0)
        {
            SettingsDhtBootstrapStatusTextBlock.Text = Loc.T("Введите адрес DHT-узла внутри сегмента: ip:порт.");
            return;
        }

        try
        {
            rustBridge.AddDhtBootstrapNode(addr);
            SettingsDhtBootstrapAddressTextBox.Text = string.Empty;
            SettingsDhtBootstrapStatusTextBlock.Text =
                Loc.T("Узел добавлен. Вступит в силу при следующем запуске профиля.");
        }
        catch (Exception ex)
        {
            SettingsDhtBootstrapStatusTextBlock.Text = Loc.F("Не удалось добавить: {0}", ex.Message);
        }

        RefreshDhtBootstrap();
    }

    private void RemoveDhtBootstrapNode(string address)
    {
        try
        {
            rustBridge.RemoveDhtBootstrapNode(address);
            SettingsDhtBootstrapStatusTextBlock.Text = Loc.T("Узел удалён.");
        }
        catch (Exception ex)
        {
            SettingsDhtBootstrapStatusTextBlock.Text = Loc.F("Не удалось удалить: {0}", ex.Message);
        }

        RefreshDhtBootstrap();
    }

    // Export the configured bootstrap list as an `om3dhtboot:` token to the clipboard — the
    // contact-independent out-of-band seed channel (step A). See dht-bootstrap-mesh-propagation.md.
    private void OnExportDhtBootstrapBundleClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            string token = rustBridge.ExportDhtBootstrapBundle();
            SettingsDhtBootstrapBundleStatusTextBlock.Text = Features.Shared.ClipboardText.Set(token)
                ? Loc.T("Список скопирован как токен om3dhtboot:. Опубликуйте его внутри сегмента — импортировать сможет кто угодно.")
                : Features.Shared.ClipboardText.Busy;
        }
        catch (Exception ex)
        {
            SettingsDhtBootstrapBundleStatusTextBlock.Text = Loc.F("Не удалось экспортировать: {0}", ex.Message);
        }
    }

    // Import a pasted `om3dhtboot:` token, merging its nodes into the configured list (step A).
    private void OnImportDhtBootstrapBundleClicked(object sender, RoutedEventArgs e)
    {
        string token = (SettingsDhtBootstrapBundleTextBox.Text ?? string.Empty).Trim();
        if (token.Length == 0)
        {
            SettingsDhtBootstrapBundleStatusTextBlock.Text = Loc.T("Вставьте токен om3dhtboot:… для импорта.");
            return;
        }

        try
        {
            long added = rustBridge.ImportDhtBootstrapBundle(token);
            SettingsDhtBootstrapBundleTextBox.Text = string.Empty;
            SettingsDhtBootstrapBundleStatusTextBlock.Text = added > 0
                ? Loc.F("Импортировано новых узлов: {0}.", added)
                : Loc.T("Все узлы из бандла уже были в списке.");
        }
        catch (Exception ex)
        {
            SettingsDhtBootstrapBundleStatusTextBlock.Text = Loc.F("Не удалось импортировать: {0}", ex.Message);
        }

        RefreshDhtBootstrap();
    }

    // --- Live DHT-status poll + immediate apply -------------------------------------------------------

    /// Start (or resume) the 3s poll of dht_rendezvous_status while the Settings section is visible, and
    /// fire one poll right away so the indicator is current without waiting a full interval.
    private void StartDhtStatusPolling()
    {
        if (dhtStatusPollTimer is null)
        {
            dhtStatusPollTimer = DispatcherQueue.CreateTimer();
            dhtStatusPollTimer.Interval = TimeSpan.FromSeconds(3);
            dhtStatusPollTimer.Tick += (_, _) => PollDhtStatusOnce();
        }

        if (!dhtStatusPollTimer.IsRunning)
        {
            dhtStatusPollTimer.Start();
        }

        PollDhtStatusOnce();
    }

    private void StopDhtStatusPolling() => dhtStatusPollTimer?.Stop();

    /// One status read OFF the UI thread (the `nodes` IPC has a short timeout but must never block the UI),
    /// marshaled back to update the indicator. Guarded so a slow read can't pile up overlapping polls.
    private void PollDhtStatusOnce()
    {
        if (dhtPollInFlight)
        {
            return;
        }

        dhtPollInFlight = true;
        _ = Task.Run(() =>
        {
            RustBridge.DhtRendezvousStatus? status = TryGetDhtStatus();
            System.Collections.Generic.IReadOnlyList<Core.RendezvousProviderDto>? providers = null;
            try
            {
                providers = rustBridge.ListRendezvousProviders();
            }
            catch
            {
                // core not readable yet — keep the status lines as they are
            }

            DispatcherQueue.TryEnqueue(() =>
            {
                dhtPollInFlight = false;
                ApplyDhtLiveStatus(status);
                if (providers is not null)
                {
                    ApplyProviderStatuses(providers);
                }
            });
        });
    }

    /// Apply the DHT toggles IMMEDIATELY: respawn the rendezvous runtime (a child-process spawn — OFF the
    /// UI thread) so the helper starts now instead of on the next dial, then refresh the live status.
    private void ApplyDhtToggleImmediately()
    {
        StartDhtStatusPolling();
        _ = Task.Run(() =>
        {
            try
            {
                rustBridge.RespawnRendezvousRuntime();
            }
            catch
            {
                // Best-effort: the flag is already persisted, so it still applies on the next spawn.
            }

            RustBridge.DhtRendezvousStatus? status = TryGetDhtStatus();
            DispatcherQueue.TryEnqueue(() => ApplyDhtLiveStatus(status));
        });
    }

    /// The swarm answers within seconds when the network lets it through; half a minute with no node
    /// at all is a network that drops DHT traffic, not a slow join (the core's DHT_BLOCKED_AFTER_MS).
    private const long DhtBlockedAfterMs = 30_000;

    private RustBridge.DhtRendezvousStatus? TryGetDhtStatus()
    {
        try
        {
            return rustBridge.GetDhtRendezvousStatus();
        }
        catch
        {
            return null; // core not readable yet (pre-sign-in) — leave the current text
        }
    }

    private void ApplyDhtLiveStatus(RustBridge.DhtRendezvousStatus? status)
    {
        if (status is null)
        {
            return; // unknown — keep whatever the interim/refresh set
        }

        shownDhtStatus = status;
        ShowProviderStatuses();

        // Immediate-apply also makes the entry-node public address appear without a manual refresh —
        // flip the status text from "поднимается…" to ready and show the shareable address live.
        if (status.EntryNodeEnabled && !string.IsNullOrWhiteSpace(status.EntryEndpoint))
        {
            SettingsDhtEntryNodeAddressPanel.Visibility = Visibility.Visible;
            SettingsDhtEntryNodeAddressTextBlock.Text = status.EntryEndpoint;
            SettingsDhtEntryNodeStatusTextBlock.Text =
                Loc.T("🟢 Ваш узел — точка входа сегмента. Адрес ниже раздайте; после перезапуска порт может смениться.");
        }
    }

    /// How our own node in the swarm is doing: the line of the Mainline row.
    private static (LinkDot Dot, string Text) DescribeDht(RustBridge.DhtRendezvousStatus status) =>
        !status.Running ? (LinkDot.Warning, Loc.T("Запускается…"))
        : status.NodeCount > 0 ? (LinkDot.Good, Loc.F("На связи {0} {1}", status.NodeCount, NodesWord(status.NodeCount)))
        : status.EmptyForMs >= DhtBlockedAfterMs ? DhtBlockedStatus(status.WayIn, status.FriendProxy)
        : (LinkDot.Warning, Loc.T("Подключаемся…"));

    /// Our own Mainline sees no swarm: the network drops DHT traffic. The core then goes in through a
    /// friend's engine or the pkarr relays and says which way the last op went.
    private static (LinkDot Dot, string Text) DhtBlockedStatus(string? wayIn, bool friendProxy) => wayIn switch
    {
        "friend" => (LinkDot.Warning, Loc.T("Сеть не пропускает Mainline — ищем через друга.")),
        "pkarr relays" => (LinkDot.Warning, Loc.T("Сеть не пропускает Mainline — ищем через pkarr-relay (по HTTPS).")),
        "none" => (LinkDot.Bad, Loc.T("Сеть не пропускает Mainline, обходы не отвечают. Ищем через другие ящики.")),
        // Not tried yet: the way in is taken by the next search for a contact (every few minutes).
        _ when friendProxy => (LinkDot.Warning, Loc.T("Сеть не пропускает Mainline — со следующего поиска пойдём через друга.")),
        _ => (LinkDot.Bad, Loc.T("Сеть не пропускает Mainline — со следующего поиска пойдём через pkarr-relay.")),
    };

    /// Russian plural for "узел" (1 узел / 2–4 узла / 5+ узлов, with the 11–14 exception).
    private static string NodesWord(long count)
    {
        long mod100 = count % 100;
        long mod10 = count % 10;
        if (mod100 is >= 11 and <= 14)
        {
            return Loc.T("узлов");
        }

        return mod10 switch
        {
            1 => Loc.T("узел"),
            >= 2 and <= 4 => Loc.T("узла"),
            _ => Loc.T("узлов"),
        };
    }

    private void RefreshRendezvousProviders()
    {
        StackPanel list = SettingsProvidersListPanel;
        list.Children.Clear();
        providerStatusLines.Clear();

        System.Collections.Generic.IReadOnlyList<Core.RendezvousProviderDto> providers;
        try
        {
            providers = rustBridge.ListRendezvousProviders();
        }
        catch (Exception)
        {
            // Core not readable yet (still initializing / pre-sign-in). The card repopulates when the
            // Settings section is shown again — surface that instead of a blank line.
            SettingsRendezvousSegmentStatusTextBlock.Text =
                Loc.T("Список способов встречи появится после инициализации ядра.");
            return;
        }

        UpdateRendezvousSegmentStatus(providers);
        UpdateLocalConnectivityStatus();

        // What a kind of box costs is said once, on its first row: six Nostr relays repeated the same
        // paragraph six times (owner, 2026-10-13).
        var explained = new System.Collections.Generic.HashSet<string>();
        foreach (Core.RendezvousProviderDto provider in providers)
        {
            list.Children.Add(BuildRendezvousProviderRow(provider, explained.Add(provider.Kind)));
        }

        ApplyProviderStatuses(providers);
    }

    // How many couriers this profile posts to and looks at, and how many of them live inside the local
    // segment (reachable when the outside internet is cut off).
    private void UpdateRendezvousSegmentStatus(
        System.Collections.Generic.IReadOnlyList<Core.RendezvousProviderDto> providers)
    {
        int posting = 0, reading = 0, local = 0;
        foreach (Core.RendezvousProviderDto provider in providers)
        {
            if (provider.Mode == "off")
            {
                continue;
            }

            if (provider.Mode == "publish_read")
            {
                posting++;
            }
            else
            {
                reading++;
            }

            if (IsLocalProviderUrl(provider.Url))
            {
                local++;
            }
        }

        SettingsRendezvousSegmentStatusTextBlock.Text = local == 0
            ? Loc.T("Своего ящика в локальной сети нет — без внешнего интернета новых собеседников не встретить.")
            : Loc.F("Ящиков в локальной сети: {0} — встреча работает и без внешнего интернета.", local);
    }

    // Honest local status from the mesh connection state (no new probe). LAN neighbours are found by
    // mesh multicast on its own; other subnets of a segment need a local entry node or a local
    // rendezvous provider — say so instead of a fabricated "you are isolated" verdict.
    private void UpdateLocalConnectivityStatus()
    {
        SettingsSegmentLocalStatusTextBlock.Text =
            Loc.F("Сейчас этот узел: {0}.", BuildMeshNodeStatusText());
    }

    // A provider reachable only inside the local segment: a private/loopback/link-local IP host or a
    // .local name. Used only to label the segment status; parsing failures count as non-local.
    private static bool IsLocalProviderUrl(string url)
    {
        if (!Uri.TryCreate(url, UriKind.Absolute, out Uri? parsed))
        {
            return false;
        }

        string host = parsed.Host;
        if (host.EndsWith(".local", StringComparison.OrdinalIgnoreCase))
        {
            return true;
        }

        if (!System.Net.IPAddress.TryParse(host, out System.Net.IPAddress? ip))
        {
            return false;
        }

        if (System.Net.IPAddress.IsLoopback(ip))
        {
            return true;
        }

        byte[] b = ip.GetAddressBytes();
        if (b.Length != 4)
        {
            return false;
        }

        return b[0] == 10
            || (b[0] == 192 && b[1] == 168)
            || (b[0] == 172 && b[1] >= 16 && b[1] <= 31)
            || (b[0] == 169 && b[1] == 254);
    }

    // One line while the box works: a dot and the host. Words come under it when there is something to say.
    private Border BuildRendezvousProviderRow(Core.RendezvousProviderDto provider, bool explainKind)
    {
        var grid = new Grid { ColumnSpacing = 12 };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

        Ellipse dot = NewLinkDot();
        grid.Children.Add(dot);

        var info = new StackPanel { Spacing = 2, VerticalAlignment = VerticalAlignment.Center };
        info.Children.Add(new TextBlock { Text = ProviderTitle(provider), TextWrapping = TextWrapping.Wrap });
        string about = string.Join(" · ", new[]
        {
            explainKind ? ProviderTradeOff(provider) : string.Empty,
            ProviderSourceLabel(provider.Source),
        }.Where(part => part.Length > 0));
        if (about.Length > 0)
        {
            info.Children.Add(new TextBlock
            {
                Text = about,
                Style = (Style)Application.Current.Resources["SettingCaptionTextStyle"],
            });
        }

        var line = new TextBlock { Style = (Style)Application.Current.Resources["SettingCaptionTextStyle"] };
        Features.Shared.SettingRow.HideWhenEmpty(line);
        info.Children.Add(line);
        Grid.SetColumn(info, 1);
        grid.Children.Add(info);

        var controls = new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, VerticalAlignment = VerticalAlignment.Center };
        var mode = new ComboBox { MinWidth = 200 };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(mode, ProviderTitle(provider));
        providerStatusLines[provider.Id] = (dot, line, mode);
        mode.Items.Add(Loc.T("Читать и публиковать"));
        mode.Items.Add(Loc.T("Только читать"));
        mode.Items.Add(Loc.T("Выключен"));
        suppressProviderModeChange = true;
        mode.SelectedIndex = provider.Mode switch
        {
            "read" => 1,
            "off" => 2,
            _ => 0,
        };
        suppressProviderModeChange = false;
        long id = provider.Id;
        string current = provider.Mode;
        mode.SelectionChanged += (_, _) =>
        {
            if (suppressProviderModeChange)
            {
                return;
            }

            string chosen = mode.SelectedIndex switch
            {
                1 => "read",
                2 => "off",
                _ => "publish_read",
            };
            if (chosen != current)
            {
                SetRendezvousProviderMode(id, chosen);
            }
        };
        controls.Children.Add(mode);
        if (provider.Removable)
        {
            var remove = new Button { Content = Loc.T("Удалить") };
            remove.Click += (_, _) => RemoveRendezvousProvider(id);
            controls.Children.Add(remove);
        }

        Grid.SetColumn(controls, 2);
        grid.Children.Add(controls);

        return new Border
        {
            Style = (Style)Application.Current.Resources["SettingListRowStyle"],
            Child = grid,
        };
    }

    /// The dot at the start of a row (a mailbox, a relay).
    private static Ellipse NewLinkDot(LinkDot dot = LinkDot.Idle) => new()
    {
        Width = 8,
        Height = 8,
        VerticalAlignment = VerticalAlignment.Center,
        Fill = MainWindowPresentation.LinkDotBrush(dot),
    };

    private static string ProviderTitle(Core.RendezvousProviderDto provider) => provider.Kind switch
    {
        "dht" => "Mainline (BitTorrent DHT)",
        "ntfy" => $"ntfy · {MainWindowPresentation.CourierHost(provider)}",
        _ => $"Nostr · {MainWindowPresentation.CourierHost(provider)}",
    };

    // Who sees what, and what the courier is good at — the consequence of keeping it, not its protocol.
    private static string ProviderTradeOff(Core.RendezvousProviderDto provider) => provider.Kind switch
    {
        "dht" => Loc.T("Ничей, без лимитов. Находит контакт за 1–2 минуты"),
        "ntfy" => Loc.T("Мгновенно. Сервис одной компании, видит ваш IP"),
        _ when provider.Pooled => Loc.T("Мгновенно. Каждое реле видит ваш IP и часть контактов"),
        _ => Loc.T("Мгновенно. Реле видит ваш IP и контакты, которых вы находите через него"),
    };

    // The live poll: each row's dot and line in place, and the one line for all.
    private void ApplyProviderStatuses(System.Collections.Generic.IReadOnlyList<Core.RendezvousProviderDto> providers)
    {
        shownProviders = providers;
        ShowProviderStatuses();
    }

    private void ShowProviderStatuses()
    {
        foreach (Core.RendezvousProviderDto provider in shownProviders)
        {
            if (!providerStatusLines.TryGetValue(provider.Id, out (Ellipse Dot, TextBlock Line, ComboBox Mode) row))
            {
                continue;
            }

            bool swarm = provider.Kind == "dht" && provider.Mode != "off" && shownDhtStatus is { Enabled: true };
            (LinkDot dot, string text) = swarm ? DescribeDht(shownDhtStatus!) : MainWindowPresentation.DescribeCourier(provider);
            row.Dot.Fill = MainWindowPresentation.LinkDotBrush(dot);
            // «Выключен» stands in the box beside it, «Работает» is the green dot itself.
            row.Line.Text = provider.Mode == "off" || (dot == LinkDot.Good && !swarm) ? string.Empty : text;
            // The network's own words help only who asks: in the hint, not on the page.
            string error = provider.Mode == "off" || provider.Status != "fail" ? string.Empty : provider.StatusDetail;
            ToolTipService.SetToolTip(row.Dot, string.IsNullOrWhiteSpace(error) ? text : $"{text}\n{error}");
            Microsoft.UI.Xaml.Automation.AutomationProperties.SetHelpText(row.Mode, text);
        }

        (LinkDot all, string title, string detail) = MainWindowPresentation.SummarizeCouriers(shownProviders);
        SettingsProvidersDot.Fill = MainWindowPresentation.LinkDotBrush(all);
        SettingsProvidersTitleTextBlock.Text = title;
        SettingsProvidersDetailTextBlock.Text = detail;
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(
            SettingsProvidersExpander, $"{Loc.T("Почтовые ящики")}: {title}. {detail}");
    }

    // Where this courier came from, unless it is a default: the user added it, or a friend's pairing
    // invite contributed it (so a first contact on a restrictive network converges on a working shared set).
    private static string ProviderSourceLabel(string source) => source switch
    {
        "base" => string.Empty,
        "invite" => Loc.T("из приглашения друга"),
        _ => Loc.T("добавлен вами"),
    };

    private void SetRendezvousProviderMode(long id, string mode)
    {
        try
        {
            rustBridge.SetRendezvousProviderMode(id, mode);
            SettingsProvidersStatusTextBlock.Text = mode switch
            {
                "off" => Loc.T("Выключено — уже не используется."),
                "read" => Loc.T("Теперь только ищем контакты через него, сами там не публикуемся."),
                _ => Loc.T("Включено — публикуемся и ищем контакты через него."),
            };
        }
        catch (Exception ex)
        {
            SettingsProvidersStatusTextBlock.Text = Loc.F("Не удалось изменить: {0}", ex.Message);
        }

        RefreshRendezvousProviders();
        ApplyDhtToggleImmediately(); // the runtime restarted with the new set — bring it up now
    }

    private void OnAddRendezvousProviderClicked(object sender, RoutedEventArgs e)
    {
        string url = (SettingsProviderUrlTextBox.Text ?? string.Empty).Trim();
        if (url.Length == 0)
        {
            SettingsProvidersStatusTextBlock.Text =
                Loc.T("Введите адрес: https://… для ntfy или wss://… для реле Nostr.");
            return;
        }

        try
        {
            rustBridge.AddRendezvousProvider(url);
            SettingsProviderUrlTextBox.Text = string.Empty;
            SettingsProvidersStatusTextBlock.Text = Loc.T("Добавлено и уже используется.");
        }
        catch (Exception ex)
        {
            SettingsProvidersStatusTextBlock.Text = Loc.F("Не удалось добавить: {0}", ex.Message);
        }

        RefreshRendezvousProviders();
    }

    private void RemoveRendezvousProvider(long id)
    {
        try
        {
            rustBridge.RemoveRendezvousProvider(id);
            SettingsProvidersStatusTextBlock.Text = Loc.T("Удалено.");
        }
        catch (Exception ex)
        {
            SettingsProvidersStatusTextBlock.Text = Loc.F("Не удалось удалить: {0}", ex.Message);
        }

        RefreshRendezvousProviders();
    }
}
