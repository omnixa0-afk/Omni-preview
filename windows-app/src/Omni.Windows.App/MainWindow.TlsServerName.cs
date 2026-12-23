using System;
using Microsoft.UI.Xaml.Controls;

namespace Omni.Windows.App;

// TLS server-name picker (Settings → «Для опытных»): chooses the name sent in the TLS handshake
// (QUIC ClientHello + the TCP hop's TLS). Стандартное (built-in placeholder) / Случайное (a random
// name per connection) / Своё (a fixed name the user types). Safe unilaterally — the far end ignores
// the name. Mirrors MainWindow.TransportPolicy; drives the RustBridge TLS-server-name FFI.
// See docs/decisions/tls-server-name.md.
public sealed partial class MainWindow
{
    // Guards SelectionChanged while we set SelectedIndex programmatically (mirrors the transport picker).
    private bool suppressTlsServerNameSelection;

    private ComboBox SettingsServerNameComboBox =>
        ResolveSectionElement<ComboBox>(SettingsSectionHost, nameof(SettingsServerNameComboBox));

    private TextBox SettingsServerNameCustomTextBox =>
        ResolveSectionElement<TextBox>(SettingsSectionHost, nameof(SettingsServerNameCustomTextBox));

    private TextBlock SettingsServerNameSummaryTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsServerNameSummaryTextBlock));

    private void InitializeTlsServerNamePicker()
    {
        ComboBox combo = SettingsServerNameComboBox;
        if (combo.Items.Count == 0)
        {
            combo.Items.Add(Loc.Item("Стандартное", "standard"));
            combo.Items.Add(Loc.Item("Случайное", "random"));
            combo.Items.Add(Loc.Item("Своё", "custom"));
            combo.SelectionChanged += OnTlsServerNameSelectionChanged;

            TextBox custom = SettingsServerNameCustomTextBox;
            custom.LostFocus += OnTlsServerNameCustomCommitted;
            custom.KeyDown += OnTlsServerNameCustomKeyDown;
        }
    }

    private void RefreshTlsServerNameSelection()
    {
        string name = rustBridge.GetTlsServerName();

        bool isCustom = name.StartsWith("custom:", StringComparison.Ordinal);
        string tag = isCustom ? "custom" : name;
        string customHost = isCustom ? name["custom:".Length..] : string.Empty;

        suppressTlsServerNameSelection = true;
        try
        {
            ComboBox combo = SettingsServerNameComboBox;
            int index = 0;
            for (int i = 0; i < combo.Items.Count; i++)
            {
                if (combo.Items[i] is ComboBoxItem item && item.Tag as string == tag)
                {
                    index = i;
                    break;
                }
            }

            combo.SelectedIndex = index;
            SettingsServerNameCustomTextBox.Text = customHost;
        }
        finally
        {
            suppressTlsServerNameSelection = false;
        }

        UpdateTlsServerNameUi(tag);
    }

    private void OnTlsServerNameSelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (suppressTlsServerNameSelection)
        {
            return;
        }

        if (SettingsServerNameComboBox.SelectedItem is not ComboBoxItem item || item.Tag is not string tag)
        {
            return;
        }

        UpdateTlsServerNameUi(tag);

        if (tag == "custom")
        {
            // An empty custom name is rejected by the core — persist only once a host is present.
            SettingsServerNameCustomTextBox.Focus(Microsoft.UI.Xaml.FocusState.Programmatic);
            CommitTlsServerNameCustomIfPresent();
            return;
        }

        ApplyTlsServerName(tag);
    }

    private void OnTlsServerNameCustomKeyDown(object sender, Microsoft.UI.Xaml.Input.KeyRoutedEventArgs e)
    {
        if (e.Key == global::Windows.System.VirtualKey.Enter)
        {
            e.Handled = true;
            CommitTlsServerNameCustomIfPresent();
        }
    }

    private void OnTlsServerNameCustomCommitted(object sender, Microsoft.UI.Xaml.RoutedEventArgs e)
        => CommitTlsServerNameCustomIfPresent();

    private void CommitTlsServerNameCustomIfPresent()
    {
        // Only meaningful while «Своё» is the selected choice.
        if (SettingsServerNameComboBox.SelectedItem is not ComboBoxItem item || item.Tag as string != "custom")
        {
            return;
        }

        string host = SettingsServerNameCustomTextBox.Text?.Trim() ?? string.Empty;
        if (host.Length == 0)
        {
            ShowTlsServerNameCaption(Loc.T("Введите имя сервера."));
            return;
        }

        ApplyTlsServerName("custom:" + host);
    }

    private void ApplyTlsServerName(string name)
    {
        try
        {
            rustBridge.SetTlsServerName(name);
            UpdateTlsServerNameUi(name.StartsWith("custom:", StringComparison.Ordinal) ? "custom" : name);
            // The core closes the hops we opened with the old name; they come back with the new one.
            ShowTlsServerNameCaption(Loc.T("Применено: связи переподключатся с новым именем."));
        }
        catch (Exception ex)
        {
            ShowTlsServerNameCaption(Loc.F("Не удалось изменить имя сервера: {0}", ex.Message));
        }
    }

    private void UpdateTlsServerNameUi(string tag)
    {
        SettingsServerNameCustomTextBox.Visibility = tag == "custom"
            ? Microsoft.UI.Xaml.Visibility.Visible
            : Microsoft.UI.Xaml.Visibility.Collapsed;

        // A choice applies at once, so there is nothing to say until the user changes it.
        ShowTlsServerNameCaption(string.Empty);
    }

    private void ShowTlsServerNameCaption(string text)
    {
        SettingsServerNameSummaryTextBlock.Text = text;
        SettingsServerNameSummaryTextBlock.Visibility = text.Length == 0
            ? Microsoft.UI.Xaml.Visibility.Collapsed
            : Microsoft.UI.Xaml.Visibility.Visible;
    }
}
