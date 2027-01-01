using System.Threading.Tasks;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;

namespace Omni.Windows.App;

// «Релей»: a rail item that asks once whether this computer may be a relay for everyone. The rule
// is RelayOffer; the switch itself is «Быть релеем для всех» in Settings → «Связь» (MainWindow.PublicRelays.cs).
public sealed partial class MainWindow
{
    private const string RelayOfferedKey = "relay_offered";
    private static readonly TimeSpan RelayOfferTick = TimeSpan.FromMinutes(5);

    private DispatcherQueueTimer? relayOfferTimer;
    private int relayOpenChecks;

    private void InitializeRelayOffer()
    {
        RelayOfferNavigationItem.Click += (_, _) => ShowRelayOffer();
        if (RelayOffer.HasBattery() || ReadDevicePreferencesDocument().ContainsKey(RelayOfferedKey))
        {
            return;
        }

        relayOfferTimer = DispatcherQueue.CreateTimer();
        relayOfferTimer.Interval = RelayOfferTick;
        relayOfferTimer.Tick += async (_, _) => await LookWhetherToOfferRelayAsync();
        relayOfferTimer.Start();
    }

    private async Task LookWhetherToOfferRelayAsync()
    {
        bool open, relay, usualPrivacy;
        try
        {
            (open, relay, usualPrivacy) = await Task.Run(() => (
                rustBridge.GetTcpListenerStatus().State == TcpListenerState.Open,
                rustBridge.GetPublicRelayRole().On,
                rustBridge.GetConnectionPrivacyMode() == "auto"));
        }
        catch (Exception)
        {
            open = relay = usualPrivacy = false; // nobody is signed in
        }

        relayOpenChecks = RelayOffer.Count(relayOpenChecks, open);
        bool offer = RelayOffer.IsFor(relayOpenChecks, relay, usualPrivacy, hasBattery: false, LinkCostProbe.Read());
        RelayOfferNavigationItem.Visibility = offer ? Visibility.Visible : Visibility.Collapsed;
    }

    private void ShowRelayOffer()
    {
        Flyout flyout = new() { Placement = Microsoft.UI.Xaml.Controls.Primitives.FlyoutPlacementMode.RightEdgeAlignedBottom };
        TextBlock Line(string text, bool title = false) => new()
        {
            Text = text,
            TextWrapping = TextWrapping.WrapWholeWords,
            FontWeight = title ? Microsoft.UI.Text.FontWeights.SemiBold : Microsoft.UI.Text.FontWeights.Normal,
        };
        TextBlock failure = Line(string.Empty);
        failure.Visibility = Visibility.Collapsed;
        Button yes = new() { Content = Loc.T("Помогать"), Style = (Style)Application.Current.Resources["AccentPrimaryButtonStyle"] };
        yes.Click += (_, _) =>
        {
            try
            {
                Core.PublicRelayRole role = rustBridge.GetPublicRelayRole();
                rustBridge.SetPublicRelayRole(true, role.Name, role.LimitMbit);
                LoadPublicRelayRole();
                AppTrace.Write("app/relay-offer", "agreed");
                flyout.Hide();
            }
            catch (Exception ex)
            {
                failure.Text = Loc.F("Не удалось: {0}", ex.Message);
                failure.Visibility = Visibility.Visible;
            }
        };
        Button no = new() { Content = Loc.T("Нет") };
        no.Click += (_, _) => flyout.Hide();
        flyout.Content = new StackPanel
        {
            Width = 300,
            Spacing = 10,
            Children =
            {
                Line(Loc.T("Помочь другим соединиться?"), title: true),
                Line(Loc.T("Этот компьютер доступен из интернета. Через него смогут общаться те, у кого не выходит напрямую. Прочитать или услышать их вы не сможете.")),
                Line(Loc.T("Ваш IP-адрес попадёт в открытый список, и пойдёт чужой трафик.")),
                failure,
                new StackPanel { Orientation = Orientation.Horizontal, Spacing = 8, Children = { yes, no } },
                new TextBlock
                {
                    Text = Loc.T("Включить или выключить можно в настройках, на странице «Связь»."),
                    TextWrapping = TextWrapping.WrapWholeWords,
                    Opacity = 0.7,
                },
            },
        };
        // Asked once, whatever the answer; closed without one is an answer too.
        flyout.Closed += (_, _) =>
        {
            relayOfferTimer?.Stop();
            RelayOfferNavigationItem.Visibility = Visibility.Collapsed;
            SaveDevicePreferences(document => document[RelayOfferedKey] = true);
        };
        flyout.ShowAt(RelayOfferNavigationItem);
    }
}
