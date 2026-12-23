using System;
using System.Globalization;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;

namespace Omni.Windows.App;

// Fixed TCP listen port (Settings → «Дополнительно»): the reliable relay-less inbound path. The
// ephemeral UPnP-mapped port proved unreliable live (a mobile peer's TCP reconnect to a
// phantom-forwarded map failed). When the user pins a port here AND port-forwards it on their router,
// a peer on a UDP-hostile network (mobile) reaches us relay-less over outbound TCP that survives UDP
// drops. "0"/blank = ephemeral (rely on UPnP). Drives the RustBridge tcp-listen-port FFI; applies on
// the next mesh start. See docs/decisions/tcp-direct-peer-fallback.md.
public sealed partial class MainWindow
{
    private TextBox SettingsTcpListenPortTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsTcpListenPortTextBox));

    private TextBlock SettingsTcpListenPortSummaryTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsTcpListenPortSummaryTextBlock));

    private void InitializeTcpListenPortField()
    {
        TextBox box = SettingsTcpListenPortTextBox;
        // Wire commit handlers exactly once (mirrors the server-name custom-host field).
        box.LostFocus -= OnTcpListenPortCommitted;
        box.LostFocus += OnTcpListenPortCommitted;
        box.KeyDown -= OnTcpListenPortKeyDown;
        box.KeyDown += OnTcpListenPortKeyDown;
    }

    private void RefreshTcpListenPortField()
    {
        string port = rustBridge.GetTcpListenPort();

        SettingsTcpListenPortTextBox.Text = (port.Trim() == "0") ? string.Empty : port.Trim();
        UpdateTcpListenPortSummary(port.Trim());
    }

    private void OnTcpListenPortKeyDown(object sender, Microsoft.UI.Xaml.Input.KeyRoutedEventArgs e)
    {
        if (e.Key == global::Windows.System.VirtualKey.Enter)
        {
            e.Handled = true;
            CommitTcpListenPort();
        }
    }

    private void OnTcpListenPortCommitted(object sender, Microsoft.UI.Xaml.RoutedEventArgs e)
        => CommitTcpListenPort();

    private void CommitTcpListenPort()
    {
        string raw = SettingsTcpListenPortTextBox.Text?.Trim() ?? string.Empty;
        // Blank means "clear back to ephemeral" — send "0".
        string toSend = raw.Length == 0 ? "0" : raw;

        // Validate locally so a typo surfaces a friendly message instead of a core error envelope.
        if (raw.Length != 0 &&
            (!int.TryParse(raw, NumberStyles.None, CultureInfo.InvariantCulture, out int parsed)
             || parsed < 1 || parsed > 65535))
        {
            SettingsTcpListenPortSummaryTextBlock.Text =
                Loc.T("Порт от 1 до 65535, или пусто — тогда авто.");
            return;
        }

        try
        {
            rustBridge.SetTcpListenPort(toSend);
            UpdateTcpListenPortSummary(toSend);
        }
        catch (Exception ex)
        {
            SettingsTcpListenPortSummaryTextBlock.Text = Loc.F("Не удалось задать порт: {0}", ex.Message);
        }
    }

    private TextBlock SettingsTcpListenerStateTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsTcpListenerStateTextBlock));

    private static readonly TimeSpan TcpListenerRecheckInterval = TimeSpan.FromSeconds(5);

    // Whether peers can reach our TCP listener from outside, as the core verified it (a peer completed
    // our hop handshake through the mapped port). Re-read while the verdict is pending and the page is open.
    private void RefreshTcpListenerState()
    {
        TcpListenerStatus status = rustBridge.GetTcpListenerStatus();
        string text = status.State switch
        {
            TcpListenerState.Open => Loc.F("Открыт снаружи: {0}.", status.Address),
            TcpListenerState.Closed => Loc.T("Снаружи недоступен — проверьте проброс порта на роутере и брандмауэр Windows."),
            TcpListenerState.Checking => Loc.T("Проверяем, доступен ли снаружи…"),
            _ => string.Empty,
        };
        TextBlock block = SettingsTcpListenerStateTextBlock;
        block.Text = text;
        block.Visibility = text.Length == 0
            ? Microsoft.UI.Xaml.Visibility.Collapsed
            : Microsoft.UI.Xaml.Visibility.Visible;

        if (status.State == TcpListenerState.Checking)
        {
            Microsoft.UI.Dispatching.DispatcherQueueTimer timer = DispatcherQueue.CreateTimer();
            timer.Interval = TcpListenerRecheckInterval;
            timer.IsRepeating = false;
            timer.Tick += (t, _) =>
            {
                t.Stop();
                // ReadForPage reads only while the advanced page is still the one shown.
                ReadForPage("advanced", "settings.tcp_listener_status", RefreshTcpListenerState);
            };
            timer.Start();
        }
    }

    private void UpdateTcpListenPortSummary(string port)
    {
        string applies = Loc.T(" Применится при следующем подключении.");
        SettingsTcpListenPortSummaryTextBlock.Text = (string.IsNullOrEmpty(port) || port == "0")
            ? Loc.T("Авто: порт выбирается сам, роутер открывает его по UPnP — не везде надёжно.") + applies
            : Loc.F("Откройте на роутере TCP-порт {0} для этого компьютера.", port) + applies;
    }
}
