using System;
using Microsoft.UI.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Windows.ApplicationModel.DataTransfer;

namespace Omni.Windows.App;

// «Релеи» (Settings → «Связь»): the user-managed registry of network
// entry nodes — one removable base node (the project VPS) + relays/bootstrap the user adds by ip:port.
// List + add + remove ANY node (incl. the base; the empty list still connects via LAN + invite). Mirrors
// the self-contained ConnectionPrivacy partial: resolves its own elements via the section accessor and
// drives the RustBridge network-node FFI, touching no other partial beyond one Initialize call site.
// Live per-node reachability is added in step 5 (when the mesh actually dials these entry points).
// See docs/decisions/community-volunteer-nodes.md.
public sealed partial class MainWindow
{
    private bool networkNodesAddWired;
    private string selfSeedAddresses = string.Empty;

    private StackPanel SettingsRelaysListPanel =>
        ResolveSectionElement<StackPanel>(SettingsSectionHost, nameof(SettingsRelaysListPanel));

    private TextBlock SettingsSelfSeedAddressTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsSelfSeedAddressTextBlock));

    private Button SettingsCopySelfSeedButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsCopySelfSeedButton));

    private TextBox SettingsRelayEndpointTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsRelayEndpointTextBox));

    private TextBox SettingsRelayTcpEndpointTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsRelayTcpEndpointTextBox));

    private TextBox SettingsRelayLabelTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsRelayLabelTextBox));

    private Button SettingsAddRelayButton =>
        ResolveSectionElement<Button>(SettingsSectionHost, nameof(SettingsAddRelayButton));

    private TextBlock SettingsRelaysStatusTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsRelaysStatusTextBlock));

    private void InitializeNetworkNodes()
    {
        if (!networkNodesAddWired)
        {
            SettingsAddRelayButton.Click += OnAddNetworkNodeClicked;
            SettingsCopySelfSeedButton.Click += OnCopySelfSeedClicked;
            Features.Shared.SettingRow.HideWhenEmpty(SettingsRelaysStatusTextBlock);
            networkNodesAddWired = true;
        }

        // Runs once (post-sign-in), often before the core is warm; the page re-reads when shown
        // (MainWindow.SettingsPages.cs).
        RefreshNetworkNodes();
    }

    private void RefreshNetworkNodes()
    {
        StackPanel list = SettingsRelaysListPanel;
        list.Children.Clear();
        UpdateSelfSeedAddress();

        System.Collections.Generic.IReadOnlyList<Core.NetworkNodeDto> nodes;
        try
        {
            nodes = rustBridge.ListNetworkNodes();
        }
        catch (Exception)
        {
            // Best-effort: the core may not be readable yet (pre-sign-in). Leave the list empty.
            return;
        }

        if (nodes.Count == 0)
        {
            list.Children.Add(new TextBlock
            {
                Text = Loc.T("Своих релеев нет."),
                Style = (Style)Application.Current.Resources["SettingCaptionTextStyle"],
                TextWrapping = TextWrapping.WrapWholeWords,
            });
            return;
        }

        foreach (Core.NetworkNodeDto node in nodes)
        {
            list.Children.Add(BuildNetworkNodeRow(node));
        }
    }

    private Border BuildNetworkNodeRow(Core.NetworkNodeDto node)
    {
        var grid = new Grid { ColumnSpacing = 12 };
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        grid.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });

        (Presentation.LinkDot dot, string state) = DescribeNetworkNode(node.Status);
        Microsoft.UI.Xaml.Shapes.Ellipse mark = NewLinkDot(dot);
        ToolTipService.SetToolTip(mark, state);
        grid.Children.Add(mark);

        var about = new System.Collections.Generic.List<string> { state, node.Endpoint ?? node.NodeAddressHex ?? Loc.T("адрес не задан") };
        if (node.Source == "base")
        {
            about.Add(Loc.T("базовая нода"));
        }

        if (node.BundleId is { Length: > 0 } bundleId)
        {
            string version = node.BundleVersion is { } v ? Loc.F(" · версия {0}", v) : string.Empty;
            about.Add(Loc.F("из набора друга {0}{1}", bundleId.Length > 8 ? bundleId[..8] : bundleId, version));
        }
        else if (node.Shared)
        {
            about.Add(Loc.T("предлагается друзьям"));
        }

        var info = new StackPanel { Spacing = 2, VerticalAlignment = VerticalAlignment.Center };
        info.Children.Add(new TextBlock { Text = node.Label, TextWrapping = TextWrapping.Wrap });
        info.Children.Add(new TextBlock
        {
            Text = string.Join(" · ", about),
            Style = (Style)Application.Current.Resources["SettingCaptionTextStyle"],
        });
        Grid.SetColumn(info, 1);
        grid.Children.Add(info);

        long id = node.Id;
        var menu = new MenuFlyout { Placement = Microsoft.UI.Xaml.Controls.Primitives.FlyoutPlacementMode.BottomEdgeAlignedRight };
        // A friend's relay is not passed on (R1c: first-party only), so it has no such item.
        if (node.BundleId is not { Length: > 0 })
        {
            var share = new ToggleMenuFlyoutItem { Text = Loc.T("Поделиться с друзьями"), IsChecked = node.Shared };
            share.Click += (_, _) => SetRelayShared(id, share.IsChecked);
            menu.Items.Add(share);
        }

        var remove = new MenuFlyoutItem { Text = Loc.T("Удалить") };
        remove.Click += (_, _) => RemoveNetworkNode(id);
        menu.Items.Add(remove);
        var more = new Button
        {
            Content = new FontIcon { Glyph = "\uE712", FontSize = 14 },
            Flyout = menu,
            VerticalAlignment = VerticalAlignment.Center,
        };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(more, Loc.F("Действия: {0}", node.Label));
        Grid.SetColumn(more, 2);
        grid.Children.Add(more);

        return new Border
        {
            Style = (Style)Application.Current.Resources["SettingListRowStyle"],
            Child = grid,
        };
    }

    // Honest per-node reachability from the Rust connection-state (Rust = truth): a pinned relay is
    // checked against the live mesh; a hint-only entry reads as an entry point until dialed.
    private static (Presentation.LinkDot Dot, string Text) DescribeNetworkNode(string status) => status switch
    {
        "online" => (Presentation.LinkDot.Good, Loc.T("в сети")),
        "offline" => (Presentation.LinkDot.Bad, Loc.T("не дозвонился")),
        "mesh_off" => (Presentation.LinkDot.Idle, Loc.T("сеть выключена")),
        _ => (Presentation.LinkDot.Idle, Loc.T("опознается при подключении")), // "hint" / unknown
    };

    private void OnAddNetworkNodeClicked(object sender, RoutedEventArgs e)
    {
        string endpoint = (SettingsRelayEndpointTextBox.Text ?? string.Empty).Trim();
        string tcpEndpoint = (SettingsRelayTcpEndpointTextBox.Text ?? string.Empty).Trim();
        string label = (SettingsRelayLabelTextBox.Text ?? string.Empty).Trim();
        if (endpoint.Length == 0)
        {
            SettingsRelaysStatusTextBlock.Text =
                Loc.T("Введите IP:порт (например 203.0.113.7:443), узел@IP:порт, или вставьте om3relay:-набор релеев.");
            return;
        }

        // A pasted `om3relay:` bundle is a SIGNED SET of relays at once (R1c) — verify + import it via a
        // separate path; a plain `ip:port` is the single manual hint. One field, smart dispatch so the
        // user pastes either. See docs/decisions/r1c-rotatable-white-relay.md.
        if (endpoint.StartsWith("om3relay:", StringComparison.Ordinal))
        {
            try
            {
                long imported = rustBridge.ImportRelayBundle(endpoint);
                ClearRelayInputs();
                SettingsRelaysStatusTextBlock.Text = imported > 0
                    ? Loc.F("Импортировано релеев: {0}.", imported)
                    : Loc.T("Набор релеев не новее уже сохранённого — пропущено.");
            }
            catch (Exception ex)
            {
                SettingsRelaysStatusTextBlock.Text = Loc.F("Не удалось импортировать набор: {0}", ex.Message);
            }

            RefreshNetworkNodes();
            return;
        }

        // The optional TLS-over-TCP listener rides as a "|tcp=<ip:port>" suffix the core parses
        // (R1a connection-quality ladder, rung-0 transport). See connection-quality-ladder.md.
        string token = tcpEndpoint.Length == 0 ? endpoint : $"{endpoint}|tcp={tcpEndpoint}";

        try
        {
            rustBridge.AddNetworkNode(token, label);
            ClearRelayInputs();
            SettingsRelaysStatusTextBlock.Text = Loc.T("Релей добавлен.");
        }
        catch (Exception ex)
        {
            SettingsRelaysStatusTextBlock.Text = Loc.F("Не удалось добавить: {0}", ex.Message);
        }

        RefreshNetworkNodes();
    }

    private void ClearRelayInputs()
    {
        SettingsRelayEndpointTextBox.Text = string.Empty;
        SettingsRelayTcpEndpointTextBox.Text = string.Empty;
        SettingsRelayLabelTextBox.Text = string.Empty;
    }

    // Peer-as-hub: this node's own LAN dial address(es) to hand a friend out-of-band so they add it
    // above as a segment entry point. Port = the TRANSPORT (QUIC) local port from the core — the same
    // socket generate_reach_token shares, i.e. what a same-segment peer actually dials (NOT the discovery
    // listener port). IPs = private RFC1918 IPv4 from the core's interface inventory (a pure C# read).
    private void UpdateSelfSeedAddress()
    {
        int port;
        try
        {
            string endpoint = rustBridge.GetLocalTransportEndpoint();
            int colon = endpoint.LastIndexOf(':');
            if (colon < 0 || !int.TryParse(endpoint[(colon + 1)..], out port) || port <= 0)
            {
                selfSeedAddresses = string.Empty;
                SettingsSelfSeedAddressTextBlock.Text = string.Empty;
                SettingsCopySelfSeedButton.IsEnabled = false;
                return;
            }
        }
        catch (Exception)
        {
            // Mesh not started / core not ready — no dialable transport port yet.
            selfSeedAddresses = string.Empty;
            SettingsSelfSeedAddressTextBlock.Text =
                Loc.T("Локальный адрес появится, когда запустится сеть.");
            SettingsCopySelfSeedButton.IsEnabled = false;
            return;
        }

        var addresses = new System.Collections.Generic.List<string>();
        try
        {
            foreach (Core.NetworkInterfaceSnapshot iface in rustBridge.GetLocalNetworkInventory())
            {
                if (!iface.IsUp || iface.IsVirtual || iface.IsLoopback)
                {
                    continue;
                }

                foreach (string ip in iface.IPv4Addresses)
                {
                    if (IsPrivateIPv4(ip))
                    {
                        addresses.Add($"{ip}:{port}");
                    }
                }
            }
        }
        catch (Exception)
        {
            // Inventory read failed; fall through to the manual-IP hint.
        }

        if (addresses.Count == 0)
        {
            selfSeedAddresses = string.Empty;
            SettingsSelfSeedAddressTextBlock.Text =
                Loc.F("Транспорт слушает порт {0}. LAN-адрес не определён автоматически — дайте другу «ваш-LAN-IP:{1}» (IP: команда ipconfig).", port, port);
            SettingsCopySelfSeedButton.IsEnabled = false;
            return;
        }

        selfSeedAddresses = string.Join(Environment.NewLine, addresses);
        SettingsSelfSeedAddressTextBlock.Text = Loc.T("Ваш локальный адрес для сегмента: ") + string.Join(", ", addresses);
        SettingsCopySelfSeedButton.IsEnabled = true;
    }

    private void OnCopySelfSeedClicked(object sender, RoutedEventArgs e)
    {
        if (selfSeedAddresses.Length == 0)
        {
            return;
        }

        SettingsRelaysStatusTextBlock.Text = Features.Shared.ClipboardText.Set(selfSeedAddresses)
            ? Loc.T("Локальный адрес скопирован. Передайте его другу вне сети.")
            : Features.Shared.ClipboardText.Busy;
    }

    private static bool IsPrivateIPv4(string ip)
    {
        if (!System.Net.IPAddress.TryParse(ip, out System.Net.IPAddress? addr))
        {
            return false;
        }

        byte[] b = addr.GetAddressBytes();
        if (b.Length != 4)
        {
            return false;
        }

        return b[0] == 10
            || (b[0] == 192 && b[1] == 168)
            || (b[0] == 172 && b[1] >= 16 && b[1] <= 31)
            || (b[0] == 169 && b[1] == 254);
    }

    private void RemoveNetworkNode(long id)
    {
        try
        {
            rustBridge.RemoveNetworkNode(id);
            SettingsRelaysStatusTextBlock.Text = Loc.T("Узел удалён.");
        }
        catch (Exception ex)
        {
            SettingsRelaysStatusTextBlock.Text = Loc.F("Не удалось удалить: {0}", ex.Message);
        }

        RefreshNetworkNodes();
    }

    // R1c inc.3b: flag/unflag a relay as part of MY bundle, auto-propagated to approved friends over
    // the per-pair beacon (the core bumps my bundle version so the rotation propagates).
    private void SetRelayShared(long id, bool shared)
    {
        try
        {
            rustBridge.SetRelayShared(id, shared);
            SettingsRelaysStatusTextBlock.Text = shared
                ? Loc.T("Релей будет предлагаться друзьям.")
                : Loc.T("Релей больше не предлагается друзьям.");
        }
        catch (Exception ex)
        {
            SettingsRelaysStatusTextBlock.Text = Loc.F("Не удалось изменить: {0}", ex.Message);
        }

        RefreshNetworkNodes();
    }
}
