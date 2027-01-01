using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Proxy;

/// The «Прокси» section (docs/architecture/friend-exit-proxy.md, stage 2). «Подключение»: choose a
/// device (own or a contact's), connect, copy the local SOCKS5 settings into an application, carry
/// the Windows system proxy and Omni's couriers through it. «Правила»: which connections go through
/// it (ProxySectionControl.Rules.cs). «Мой
/// выход»: how this device lets traffic out, whom it lets out (per device, ask or unattended), who is
/// connected now, and the questions waiting. The core decides; the section shows its snapshot.
public sealed partial class ProxySectionControl : UserControl
{
    private RustBridge? bridge;
    private ExitSnapshotRecord? snapshot;
    // Rebuilt only when what they show changed: a rebuild under the person's hands loses a choice.
    private string connectSignature = string.Empty;
    private string settingsSignature = string.Empty;
    private string listsSignature = string.Empty;
    private string? chosenDevice;
    private string? focusContactId;
    private bool reading;
    private readonly DispatcherTimer refreshTimer = new() { Interval = TimeSpan.FromSeconds(1) };
    private readonly StackPanel settingsHost = new() { Spacing = 8 };
    private readonly StackPanel listsHost = new() { Spacing = 12 };

    /// A confirmation the window shows (title, text, yes) → true on yes.
    public Func<string, string, string, Task<bool>>? Confirm { get; set; }

    public ProxySectionControl()
    {
        InitializeComponent();
        ExitPanel.Children.Add(settingsHost);
        ExitPanel.Children.Add(listsHost);
        BuildRulesTab();
        ProxyPivot.SelectionChanged += (_, _) =>
        {
            if (ProxyPivot.SelectedIndex == RulesTabIndex && !rulesDirty)
            {
                _ = LoadRulesAsync();
            }
        };
        refreshTimer.Tick += (_, _) => _ = RefreshAsync();
    }

    internal void Attach(RustBridge rustBridge) => bridge = rustBridge;

    /// The profile is left: its unsaved rules are not the next one's.
    internal void Forget()
    {
        rules.Clear();
        rulesLoaded = false;
        rulesDirty = false;
        chosenDevice = null;
        snapshot = null;
        connectSignature = settingsSignature = listsSignature = string.Empty;
    }

    /// Show the section; `contactId` — open «Подключение» on that contact's device.
    internal void Activate(string? contactId = null)
    {
        Visibility = Visibility.Visible;
        if (contactId is not null)
        {
            focusContactId = contactId;
            chosenDevice = null;
            connectSignature = string.Empty;
            ProxyPivot.SelectedIndex = 0;
        }
        _ = RefreshAsync();
        if (!rulesDirty)
        {
            _ = LoadRulesAsync();
        }
        refreshTimer.Start();
    }

    private const int RulesTabIndex = 1;
    private const int ExitTabIndex = 2;

    /// Open a tab by name: connect, rules or exit (the UI test channel's `nav proxy <tab>`).
    internal void ShowTab(string tab)
    {
        ProxyPivot.SelectedIndex = tab switch
        {
            "rules" => RulesTabIndex,
            "exit" => ExitTabIndex,
            _ => 0,
        };
    }

    /// Open «Мой выход» (a question came).
    internal void ShowExitTab()
    {
        ProxyPivot.SelectedIndex = ExitTabIndex;
    }

    internal void Deactivate()
    {
        Visibility = Visibility.Collapsed;
        refreshTimer.Stop();
        geoListsTimer.Stop();
    }

    private async Task RefreshAsync()
    {
        if (bridge is not { IsInitialized: true } || reading)
        {
            return;
        }
        reading = true;
        try
        {
            RustBridge b = bridge;
            Apply(await Task.Run(b.GetExitSnapshot));
        }
        catch (Exception ex)
        {
            ShowError(ex.Message);
        }
        finally
        {
            reading = false;
        }
    }

    private async Task RunAsync(Func<RustBridge, ExitSnapshotRecord> command)
    {
        if (bridge is not { IsInitialized: true })
        {
            return;
        }
        try
        {
            RustBridge b = bridge;
            Apply(await Task.Run(() => command(b)));
            ProxyErrorBar.IsOpen = false;
        }
        catch (Exception ex)
        {
            // Refused: the switches go back to what the core has.
            connectSignature = settingsSignature = string.Empty;
            if (snapshot is { } known)
            {
                Apply(known);
            }
            ShowError(ex.Message);
        }
    }

    private void ShowError(string message)
    {
        ProxyErrorBar.Message = message;
        ProxyErrorBar.IsOpen = true;
    }

    private void Apply(ExitSnapshotRecord next)
    {
        snapshot = next;
        string connect = string.Join("|", next.MeshRunning,
            string.Join(",", next.Devices.Select(d => $"{Key(d.AccountId, d.DeviceId)}:{d.Reachable}:{d.OwnerName}:{d.DeviceLabel}:{d.OfferedMode}")),
            next.Client is { } c ? $"{c.AccountId}/{c.DeviceId}/{c.State}/{c.ProxyPort}/{c.Detail}/{c.SystemProxy}/{c.CouriersViaExit}" : "-");
        if (connect != connectSignature)
        {
            connectSignature = connect;
            BuildConnect(next);
        }
        string settings = $"{next.Settings.Way.Kind}/{next.Settings.Way.Port}/{next.Settings.Paused}/{next.Settings.LimitMbit}";
        if (settings != settingsSignature)
        {
            settingsSignature = settings;
            BuildSettings(next.Settings);
        }
        string lists = string.Join("|",
            string.Join(",", next.Devices.Select(d => $"{Key(d.AccountId, d.DeviceId)}:{d.GrantedMode}:{d.OwnerName}:{d.DeviceLabel}")),
            string.Join(",", next.Served.Select(s => $"{s.SessionIdHex}:{s.Streams}")),
            string.Join(",", next.Asks.Select(a => a.SessionIdHex)));
        if (lists != listsSignature)
        {
            listsSignature = lists;
            BuildLists(next);
        }
    }

    private static string Key(string accountId, string deviceId) => accountId + "/" + deviceId;

    /// "Имя · устройство", or "Моё · устройство" for our own.
    internal static string DeviceTitle(string? ownerName, string deviceLabel)
        => $"{(string.IsNullOrWhiteSpace(ownerName) ? Loc.T("Моё") : ownerName)} · {deviceLabel}";

    private string TitleOf(string accountId, string deviceId)
    {
        ExitDeviceRecord? device = snapshot?.Devices.FirstOrDefault(d => d.AccountId == accountId && d.DeviceId == deviceId);
        return device is null ? Loc.T("Устройство") : DeviceTitle(device.OwnerName, device.DeviceLabel);
    }

    /// What A's session state means, in the user's words.
    internal static string ClientStateText(string state, string? detail) => state switch
    {
        "waiting" => Loc.T("Ждём подтверждения"),
        "connecting" => Loc.T("Подключаемся…"),
        "connected" => Loc.T("Подключено"),
        "declined" => Loc.T("Владелец отклонил запрос"),
        "no_grant" => Loc.T("Доступ ещё не выдан"),
        "unavailable" => Loc.T("Выход на устройстве сейчас недоступен"),
        "no_answer" => Loc.T("Нет ответа"),
        "lost" => Loc.T("Потерян маршрут до устройства"),
        _ => string.IsNullOrWhiteSpace(detail) ? Loc.T("Не удалось подключиться") : Loc.F("Не удалось подключиться: {0}", detail),
    };

    internal static string ModeText(string? mode) => mode == "unattended" ? Loc.T("без вопроса") : Loc.T("спрашивать");

    /// What the device told us of our exit through it, for the device list.
    internal static string OfferText(string? offered) => offered switch
    {
        "unattended" => Loc.T(" · доступ без вопроса"),
        "ask" => Loc.T(" · доступ с подтверждением"),
        _ => Loc.T(" · доступ не выдан"),
    };

    private static TextBlock Heading(string text) => new()
    {
        Text = text,
        Style = (Style)Application.Current.Resources["BodyStrongTextBlockStyle"],
        Margin = new Thickness(0, 8, 0, 0),
    };

    private static TextBlock Note(string text) => new() { Text = text, TextWrapping = TextWrapping.Wrap, Opacity = 0.75 };

    private static StackPanel Row(params UIElement[] children)
    {
        StackPanel row = new() { Orientation = Orientation.Horizontal, Spacing = 8 };
        foreach (UIElement child in children)
        {
            row.Children.Add(child);
        }
        return row;
    }

    // --- «Подключение» -----------------------------------------------------------------------------

    private void BuildConnect(ExitSnapshotRecord s)
    {
        ConnectPanel.Children.Clear();
        if (!s.MeshRunning)
        {
            ConnectPanel.Children.Add(Note(Loc.T("Сеть Omni не запущена.")));
            return;
        }
        if (s.Devices.Count == 0)
        {
            ConnectPanel.Children.Add(Note(Loc.T("Нет устройств: добавьте контакт или второе своё устройство.")));
            return;
        }

        ExitClientRecord? client = s.Client;
        chosenDevice ??= client is not null
            ? Key(client.AccountId, client.DeviceId)
            : s.Devices.Where(d => focusContactId is null || d.ContactId == focusContactId)
                .OrderByDescending(d => d.OfferedMode is not null)
                .ThenByDescending(d => d.Reachable)
                .Select(d => Key(d.AccountId, d.DeviceId))
                .FirstOrDefault() ?? Key(s.Devices[0].AccountId, s.Devices[0].DeviceId);

        ConnectPanel.Children.Add(Heading(Loc.T("Через какое устройство")));
        ComboBox devices = new() { MinWidth = 320 };
        AutomationProperties_SetId(devices, "ProxyDeviceCombo");
        foreach (ExitDeviceRecord device in s.Devices)
        {
            string key = Key(device.AccountId, device.DeviceId);
            devices.Items.Add(new ComboBoxItem
            {
                Content = DeviceTitle(device.OwnerName, device.DeviceLabel) + OfferText(device.OfferedMode) + (device.Reachable ? string.Empty : Loc.T(" · не в сети")),
                Tag = key,
            });
            if (key == chosenDevice)
            {
                devices.SelectedIndex = devices.Items.Count - 1;
            }
        }
        devices.SelectionChanged += (_, _) => chosenDevice = (devices.SelectedItem as ComboBoxItem)?.Tag as string;
        ConnectPanel.Children.Add(devices);

        bool busy = client?.State is "waiting" or "connecting" or "connected";
        if (client is not null)
        {
            ConnectPanel.Children.Add(Heading(Loc.T("Состояние")));
            ConnectPanel.Children.Add(Note($"{TitleOf(client.AccountId, client.DeviceId)} — {ClientStateText(client.State, client.Detail)}"));
        }

        Button connect = new() { Content = Loc.T("Подключить"), Style = (Style)Application.Current.Resources["AccentButtonStyle"], IsEnabled = !busy };
        AutomationProperties_SetId(connect, "ProxyConnectButton");
        connect.Click += (_, _) =>
        {
            string[] parts = (chosenDevice ?? string.Empty).Split('/', 2);
            if (parts.Length == 2)
            {
                _ = RunAsync(b => b.ConnectExit(parts[0], parts[1]));
            }
        };
        Button disconnect = new() { Content = Loc.T("Отключить"), IsEnabled = client is not null };
        AutomationProperties_SetId(disconnect, "ProxyDisconnectButton");
        disconnect.Click += (_, _) => _ = RunAsync(b => b.DisconnectExit());
        ConnectPanel.Children.Add(Row(connect, disconnect));

        if (client is { State: "connected", ProxyHost: not null, ProxyPort: not null })
        {
            ConnectPanel.Children.Add(Heading(Loc.T("Локальный SOCKS5")));
            ConnectPanel.Children.Add(new TextBlock
            {
                Text = Loc.F("Адрес {0}:{1}", client.ProxyHost, client.ProxyPort),
                IsTextSelectionEnabled = true,
                FontFamily = new Microsoft.UI.Xaml.Media.FontFamily("Consolas"),
            });
            Button copy = new() { Content = Loc.T("Скопировать настройки") };
            copy.Click += (_, _) =>
            {
                if (!Shared.ClipboardText.Set($"{client.ProxyHost}:{client.ProxyPort}"))
                {
                    ShowError(Shared.ClipboardText.Busy);
                }
            };
            ConnectPanel.Children.Add(copy);
            ConnectPanel.Children.Add(Note(Loc.T("Укажите этот адрес как SOCKS5 или HTTP-прокси в приложении. Адрес сохраняется между подключениями. Что идёт через друга, а что напрямую — на вкладке «Правила».")));
        }

        if (client is not null)
        {
            ToggleSwitch system = new()
            {
                Header = Loc.T("Системный прокси Windows"),
                IsOn = client.SystemProxy,
                OnContent = Loc.T("Через это подключение"),
                OffContent = Loc.T("Не менять"),
            };
            AutomationProperties_SetId(system, "ProxySystemToggle");
            system.Toggled += (_, _) =>
            {
                if (system.IsOn != client.SystemProxy)
                {
                    bool on = system.IsOn; // here: from the pool the control throws
                    _ = RunAsync(b => b.SetSystemProxy(on));
                }
            };
            ConnectPanel.Children.Add(system);
            ConnectPanel.Children.Add(Note(Loc.T("Браузер и другие программы, которые берут прокси из Windows, пойдут через этот прокси, пока подключение есть. После отключения настройка Windows вернётся.")));

            ToggleSwitch couriers = new()
            {
                Header = Loc.T("Поиск устройств Omni через друга"),
                IsOn = client.CouriersViaExit,
                OnContent = Loc.T("Да"),
                OffContent = Loc.T("Нет, напрямую"),
            };
            AutomationProperties_SetId(couriers, "ProxyCouriersToggle");
            couriers.Toggled += (_, _) =>
            {
                if (couriers.IsOn != client.CouriersViaExit)
                {
                    bool on = couriers.IsOn;
                    _ = RunAsync(b => b.SetCouriersViaExit(on));
                }
            };
            ConnectPanel.Children.Add(couriers);
            ConnectPanel.Children.Add(Note(Loc.T("Только для поиска: сообщения, звонки и файлы Omni всегда идут напрямую.")));
        }
    }

    private static void AutomationProperties_SetId(FrameworkElement element, string id)
        => Microsoft.UI.Xaml.Automation.AutomationProperties.SetAutomationId(element, id);

    // --- «Мой выход» ---------------------------------------------------------------------------------

    private void BuildSettings(ExitSettingsRecord settings)
    {
        settingsHost.Children.Clear();
        settingsHost.Children.Add(Heading(Loc.T("Как выпускать трафик")));
        RadioButton direct = new() { Content = Loc.T("Напрямую с этого устройства"), GroupName = "ProxyWay", IsChecked = settings.Way.Kind != "local_socks5" };
        RadioButton socks = new() { Content = Loc.T("Через локальный SOCKS5 (VPN-клиент)"), GroupName = "ProxyWay", IsChecked = settings.Way.Kind == "local_socks5" };
        NumberBox port = new()
        {
            Header = Loc.T("Порт на 127.0.0.1"),
            Minimum = 1,
            Maximum = 65535,
            Value = settings.Way.Port ?? 2080,
            Width = 160,
            SpinButtonPlacementMode = NumberBoxSpinButtonPlacementMode.Hidden,
            IsEnabled = socks.IsChecked == true,
        };
        AutomationProperties_SetId(port, "ProxyUpstreamPort");
        socks.Checked += (_, _) => port.IsEnabled = true;
        direct.Checked += (_, _) => port.IsEnabled = false;
        NumberBox limit = new()
        {
            Header = Loc.T("Предел скорости, Мбит/с"),
            PlaceholderText = Loc.T("без предела"),
            Minimum = 1,
            Maximum = 100000,
            Value = settings.LimitMbit is int mbit ? mbit : double.NaN,
            Width = 200,
            SpinButtonPlacementMode = NumberBoxSpinButtonPlacementMode.Hidden,
        };
        AutomationProperties_SetId(limit, "ProxySpeedLimit");
        Button save = new() { Content = Loc.T("Сохранить"), VerticalAlignment = VerticalAlignment.Bottom };
        save.Click += (_, _) =>
        {
            ExitWayRecord way = socks.IsChecked == true && !double.IsNaN(port.Value)
                ? new ExitWayRecord("local_socks5", (int)port.Value)
                : new ExitWayRecord("direct");
            int? cap = double.IsNaN(limit.Value) ? null : Math.Max(1, (int)limit.Value);
            _ = RunAsync(b => b.SetExitSettings(settings with { Way = way, LimitMbit = cap }));
        };
        settingsHost.Children.Add(direct);
        settingsHost.Children.Add(socks);
        settingsHost.Children.Add(Row(port, limit, save));
        settingsHost.Children.Add(Note(Loc.T("Напрямую — только публичные адреса. Через SOCKS5 — имена уходят VPN-клиенту; если он выключен, соединения получают ошибку, без обхода напрямую. Смена пути обрывает идущие соединения. Предел — на всех, кто выходит через это устройство.")));

        ToggleSwitch open = new() { Header = Loc.T("Выход включён"), IsOn = !settings.Paused, OnContent = Loc.T("Да"), OffContent = Loc.T("Приостановлен") };
        AutomationProperties_SetId(open, "ProxyExitToggle");
        open.Toggled += (_, _) =>
        {
            if (open.IsOn == !settings.Paused)
            {
                return;
            }
            bool paused = !open.IsOn;
            _ = RunAsync(b => b.SetExitSettings(settings with { Paused = paused }));
        };
        settingsHost.Children.Add(open);
    }

    private void BuildLists(ExitSnapshotRecord s)
    {
        listsHost.Children.Clear();

        if (s.Asks.Count > 0)
        {
            listsHost.Children.Add(Heading(Loc.T("Просят выход")));
            foreach (ExitAskRecord ask in s.Asks)
            {
                Button yes = new() { Content = Loc.T("Разрешить"), Style = (Style)Application.Current.Resources["AccentButtonStyle"] };
                yes.Click += (_, _) => _ = RunAsync(b => b.AnswerExitAsk(ask.SessionIdHex, true));
                Button no = new() { Content = Loc.T("Отклонить") };
                no.Click += (_, _) => _ = RunAsync(b => b.AnswerExitAsk(ask.SessionIdHex, false));
                listsHost.Children.Add(Row(new TextBlock { Text = DeviceTitle(ask.OwnerName, ask.DeviceLabel), VerticalAlignment = VerticalAlignment.Center }, yes, no));
            }
        }

        listsHost.Children.Add(Heading(Loc.T("Сейчас подключены")));
        if (s.Served.Count == 0)
        {
            listsHost.Children.Add(Note(Loc.T("Никого.")));
        }
        foreach (ExitServedRecord served in s.Served)
        {
            Button end = new() { Content = Loc.T("Завершить") };
            end.Click += (_, _) => _ = RunAsync(b => b.EndExitSession(served.SessionIdHex));
            listsHost.Children.Add(Row(
                new TextBlock { Text = Loc.F("{0} · соединений: {1}", TitleOf(served.AccountId, served.DeviceId), served.Streams), VerticalAlignment = VerticalAlignment.Center },
                end));
        }

        listsHost.Children.Add(Heading(Loc.T("Кому разрешено")));
        List<ExitDeviceRecord> granted = s.Devices.Where(d => d.GrantedMode is not null).ToList();
        if (granted.Count == 0)
        {
            listsHost.Children.Add(Note(Loc.T("Никому.")));
        }
        foreach (ExitDeviceRecord device in granted)
        {
            Button revoke = new() { Content = Loc.T("Отозвать") };
            revoke.Click += (_, _) => _ = RunAsync(b => b.SetExitGrant(device.AccountId, device.DeviceId, null));
            listsHost.Children.Add(Row(
                new TextBlock { Text = $"{DeviceTitle(device.OwnerName, device.DeviceLabel)} · {ModeText(device.GrantedMode)}", VerticalAlignment = VerticalAlignment.Center },
                revoke));
        }

        List<ExitDeviceRecord> others = s.Devices.Where(d => d.GrantedMode is null).ToList();
        if (others.Count == 0)
        {
            return;
        }
        listsHost.Children.Add(Heading(Loc.T("Добавить доступ")));
        ComboBox whom = new() { MinWidth = 260 };
        foreach (ExitDeviceRecord device in others)
        {
            whom.Items.Add(new ComboBoxItem { Content = DeviceTitle(device.OwnerName, device.DeviceLabel), Tag = device });
        }
        whom.SelectedIndex = 0;
        ComboBox mode = new() { MinWidth = 180 };
        mode.Items.Add(Loc.Item("Спрашивать каждый раз", "ask"));
        mode.Items.Add(Loc.Item("Без вопроса", "unattended"));
        mode.SelectedIndex = 0;
        Button grant = new() { Content = Loc.T("Разрешить") };
        AutomationProperties_SetId(grant, "ProxyGrantButton");
        grant.Click += async (_, _) =>
        {
            if ((whom.SelectedItem as ComboBoxItem)?.Tag is not ExitDeviceRecord device || (mode.SelectedItem as ComboBoxItem)?.Tag is not string chosen)
            {
                return;
            }
            string title = DeviceTitle(device.OwnerName, device.DeviceLabel);
            string way = s.Settings.Way.Kind == "local_socks5" ? Loc.F("через SOCKS5 :{0}", s.Settings.Way.Port) : Loc.T("напрямую");
            if (Confirm is not null
                && !await Confirm(Loc.T("Разрешить выход?"), $"{title} · {ModeText(chosen)} · {way}", Loc.T("Разрешить")))
            {
                return;
            }
            await RunAsync(b => b.SetExitGrant(device.AccountId, device.DeviceId, chosen));
        };
        listsHost.Children.Add(Row(whom, mode, grant));
    }
}
