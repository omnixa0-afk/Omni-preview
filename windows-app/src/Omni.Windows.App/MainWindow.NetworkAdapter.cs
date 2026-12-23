using System;
using System.Threading.Tasks;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;

namespace Omni.Windows.App;

// Network-adapter picker (Settings → "Для опытных"): «Авто» follows the system's route — a tunnel that
// takes the route is used, that is what it is for; an adapter picked by hand is the only one mesh
// traffic goes through, and while it is gone the node is off the network (maintainers' choice, 2026-12-17)
// with a notice on «Связь». The core keeps the choice and applies it to the running mesh at once.
// See docs/bugs/quic-stays-bound-to-the-old-interface.md.
public sealed partial class MainWindow
{
    private bool suppressNetworkAdapterSelection;

    // Only the latest read fills the picker: a read started earlier can finish later.
    private int networkAdapterReadEpoch;

    private ComboBox SettingsNetworkAdapterComboBox =>
        ResolveSectionElement<ComboBox>(SettingsSectionHost, nameof(SettingsNetworkAdapterComboBox));

    private TextBlock SettingsNetworkAdapterSummaryTextBlock =>
        ResolveSectionElement<TextBlock>(SettingsSectionHost, nameof(SettingsNetworkAdapterSummaryTextBlock));

    private InfoBar SettingsNetworkAdapterMissingInfoBar =>
        ResolveSectionElement<InfoBar>(SettingsSectionHost, nameof(SettingsNetworkAdapterMissingInfoBar));

    private void InitializeNetworkAdapterPicker()
    {
        SettingsNetworkAdapterComboBox.SelectionChanged += OnNetworkAdapterSelectionChanged;
    }

    private async void RefreshNetworkAdapterPicker() => await RefreshNetworkAdapterPickerAsync();

    private async Task RefreshNetworkAdapterPickerAsync()
    {
        int epoch = ++networkAdapterReadEpoch;
        NetworkAdaptersView view;
        try
        {
            // The adapter list is read from the system: off the UI thread.
            view = await Task.Run(rustBridge.GetNetworkAdapters);
        }
        catch (Exception ex)
        {
            if (epoch == networkAdapterReadEpoch)
            {
                SettingsNetworkAdapterSummaryTextBlock.Text = Loc.F("Не удалось прочитать адаптеры: {0}", ex.Message);
            }

            return;
        }

        if (epoch != networkAdapterReadEpoch)
        {
            return;
        }

        suppressNetworkAdapterSelection = true;
        try
        {
            ComboBox combo = SettingsNetworkAdapterComboBox;
            combo.Items.Clear();
            combo.Items.Add(Loc.Item("Авто", ""));
            int selected = 0;
            bool chosenListed = false;
            foreach (NetworkAdapterView adapter in view.Adapters)
            {
                string label = string.IsNullOrEmpty(adapter.Ipv4) ? adapter.Name : $"{adapter.Name} · {adapter.Ipv4}";
                combo.Items.Add(new ComboBoxItem { Content = label, Tag = adapter });
                if (view.Choice == "adapter" && adapter.Id == view.ChoiceId)
                {
                    selected = combo.Items.Count - 1;
                    chosenListed = true;
                }
            }

            if (view.Choice == "adapter" && !chosenListed)
            {
                // The chosen adapter is gone: it stays chosen and shown, so the user sees what is picked.
                combo.Items.Add(new ComboBoxItem
                {
                    Content = view.ChoiceName,
                    Tag = new NetworkAdapterView(view.ChoiceId, view.ChoiceName, "", false, ""),
                });
                selected = combo.Items.Count - 1;
            }

            combo.SelectedIndex = selected;
        }
        finally
        {
            suppressNetworkAdapterSelection = false;
        }

        SettingsNetworkAdapterSummaryTextBlock.Text = NetworkAdapterSummary(view);
    }

    private static string NetworkAdapterSummary(NetworkAdaptersView view) => view.Status switch
    {
        "missing" => Loc.T("Адаптер недоступен — связи нет, пока он не появится."),
        "active" when view.StatusIpv4.Length > 0 => Loc.F("Вся связь только через него. Адрес {0}.", view.StatusIpv4),
        "active" => Loc.T("Вся связь только через него."),
        "auto" when view.StatusIpv4.Length > 0 => Loc.F("Как велит система. Сейчас {0}.", view.StatusIpv4),
        _ => Loc.T("Как велит система."),
    };

    private async void OnNetworkAdapterSelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (suppressNetworkAdapterSelection || SettingsNetworkAdapterComboBox.SelectedItem is not ComboBoxItem item)
        {
            return;
        }

        string id = item.Tag is NetworkAdapterView adapter ? adapter.Id : "";
        string name = item.Tag is NetworkAdapterView named ? named.Name : "";
        try
        {
            // The core repins the running mesh's sockets and closes links made another way.
            await Task.Run(() => rustBridge.SetNetworkAdapter(id, name));
        }
        catch (Exception ex)
        {
            // The picker goes back to what the core kept; the error stays under it.
            await RefreshNetworkAdapterPickerAsync();
            SettingsNetworkAdapterSummaryTextBlock.Text = Loc.F("Не удалось сменить адаптер: {0}", ex.Message);
            return;
        }

        await RefreshNetworkAdapterPickerAsync();
    }

    // «Связь»: a notice while the adapter chosen by hand is gone.
    private async void RefreshNetworkAdapterMissingNotice()
    {
        NetworkAdaptersView? view = null;
        try
        {
            view = await Task.Run(rustBridge.GetNetworkAdapters);
        }
        catch (Exception)
        {
            // The notice is only a hint; the picker in «Для опытных» shows the error itself.
        }

        InfoBar bar = SettingsNetworkAdapterMissingInfoBar;
        bool missing = view?.Status == "missing";
        if (missing)
        {
            bar.Title = Loc.T("Нет связи");
            bar.Message = Loc.F("Выбранный адаптер «{0}» недоступен. Выберите другой или «Авто» в разделе «Для опытных».", view!.StatusName);
        }

        bar.IsOpen = missing;
    }
}
