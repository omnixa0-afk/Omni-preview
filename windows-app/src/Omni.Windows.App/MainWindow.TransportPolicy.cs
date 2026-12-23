using System;
using System.Threading.Tasks;
using Microsoft.UI.Xaml.Controls;

namespace Omni.Windows.App;

// Transport picker (Settings → "Для опытных"): the transport of OUR hop — from this node to the next
// one, a relay or the contact itself (owner, 2026-10-11: «A auto/tcp/quic B»); what the next node does
// onwards is its own setting. Авто (QUIC where it works, TCP where it does not) vs TCP (the relay
// through its TCP listener, a contact through its TCP listener — survives a UDP-hostile network) vs
// QUIC (UDP only — fastest, dead where UDP is blocked). Self-contained
// partial mirroring MainWindow.ConnectionPrivacy: resolves its own elements via the section accessor
// and drives the RustBridge transport-policy FFI, touching no other partial beyond one Initialize call
// site. See docs/decisions/connection-quality-ladder.md.
public sealed partial class MainWindow
{
    // Guards SelectionChanged while we set SelectedIndex programmatically (mirrors the privacy picker),
    // so populating the picker doesn't write the policy back.
    private bool suppressTransportPolicySelection;

    private ComboBox SettingsTransportPolicyComboBox =>
        ResolveSectionElement<ComboBox>(SettingsSectionHost, nameof(SettingsTransportPolicyComboBox));

    private TextBlock SettingsTransportPolicySummaryTextBlock =>
        ResolveSectionElement<TextBlock>(
            SettingsSectionHost,
            nameof(SettingsTransportPolicySummaryTextBlock));

    private void InitializeTransportPolicyPicker()
    {
        ComboBox combo = SettingsTransportPolicyComboBox;
        if (combo.Items.Count == 0)
        {
            combo.Items.Add(Loc.Item("Авто — QUIC, где проходит, иначе TCP", "auto"));
            combo.Items.Add(Loc.Item("TCP — надёжно, работает и без UDP", "tcp"));
            combo.Items.Add(Loc.Item("QUIC — быстрее всего, нужен UDP", "quic"));
            combo.SelectionChanged += OnTransportPolicySelectionChanged;
        }
    }

    private void RefreshTransportPolicySelection()
    {
        string policy = rustBridge.GetTransportPolicy();

        suppressTransportPolicySelection = true;
        try
        {
            ComboBox combo = SettingsTransportPolicyComboBox;
            int index = 0;
            for (int i = 0; i < combo.Items.Count; i++)
            {
                if (combo.Items[i] is ComboBoxItem item && item.Tag as string == NormalizeTransportPolicy(policy))
                {
                    index = i;
                    break;
                }
            }

            combo.SelectedIndex = index;
        }
        finally
        {
            suppressTransportPolicySelection = false;
        }

        UpdateTransportPolicySummary(policy);
    }

    // A profile saved before the two modes were renamed reads back under the old names.
    private static string NormalizeTransportPolicy(string policy) => policy switch
    {
        "relay_tcp_only" => "tcp",
        "quic_forced" => "quic",
        _ => policy,
    };

    private async void OnTransportPolicySelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (suppressTransportPolicySelection)
        {
            return;
        }

        if (SettingsTransportPolicyComboBox.SelectedItem is not ComboBoxItem item ||
            item.Tag is not string policy)
        {
            return;
        }

        try
        {
            // The core moves the running connections at once — a migration or a close per peer, and a
            // mesh restart when the relay's TCP transport was not bound — so not on the UI thread.
            await Task.Run(() => rustBridge.SetTransportPolicy(policy));
            UpdateTransportPolicySummary(policy);
        }
        catch (Exception ex)
        {
            SettingsTransportPolicySummaryTextBlock.Text = Loc.F("Не удалось сменить транспорт: {0}", ex.Message);
        }
    }

    private void UpdateTransportPolicySummary(string policy)
    {
        // The core applies it to the running connections at once (`OmniApp::set_transport_policy`).
        string applies = Loc.T(" Применяется сразу.");
        // A connection the new mode refuses is closed at once (QA 2026-10-17: a call over UDP ended
        // when the contact had no TCP listener to move to).
        string breaks = Loc.T(" Идущий звонок может прерваться.");
        // The setting is about the first hop only: to the relay, or straight to the contact.
        SettingsTransportPolicySummaryTextBlock.Text = policy switch
        {
            "tcp" or "relay_tcp_only" =>
                Loc.T("До ближайшего узла только по TCP: для сетей, где режут UDP. Медленнее.") + applies + breaks,
            "quic" or "quic_forced" =>
                Loc.T("До ближайшего узла только по UDP. Если сеть его режет, связи не будет.") + applies + breaks,
            _ =>
                Loc.T("Подходит большинству."),
        };
    }
}
