using System;
using System.Collections.Generic;
using System.Linq;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// Remote access overview in Settings (docs/decisions/remote-access-for-contacts.md): read-only list
// of who may control this computer, plus "revoke all". The per-contact grant is edited in the
// contact card; this surface only shows and withdraws. No session, no input.
public sealed partial class MainWindow
{
    private void RenderRemoteAccessSettings()
    {
        (List<ContactRemoteAccessRecord>? granted, Dictionary<string, string>? names) = ReadRemoteAccess();
        if (granted is not null && names is not null)
        {
            ShowRemoteAccess(granted, names);
        }
    }

    private (List<ContactRemoteAccessRecord>? Granted, Dictionary<string, string>? Names) ReadRemoteAccess()
    {
        List<ContactRemoteAccessRecord> granted;
        Dictionary<string, string> names;
        try
        {
            granted = rustBridge.ListContactRemoteAccess()
                .Where(record => record.GrantedMode is not null)
                .ToList();
            names = rustBridge.ListContacts()
                .GroupBy(contact => contact.ContactId, StringComparer.Ordinal)
                .ToDictionary(group => group.Key, group => MainWindowPresentation.ContactTitle(group.First()), StringComparer.Ordinal);
        }
        catch (Exception)
        {
            // Profile not ready — leave the last rendered state; the next settings render retries.
            return (null, null);
        }

        return (granted, names);
    }

    private void ShowRemoteAccess(List<ContactRemoteAccessRecord> granted, Dictionary<string, string> names)
    {
        SettingsRemoteAccessList.ItemsSource = granted
            .Select(record =>
            {
                string name = names.TryGetValue(record.ContactId, out string? petname) && !string.IsNullOrWhiteSpace(petname)
                    ? petname
                    : record.ContactId;
                string mode = record.GrantedMode == "unattended" ? Loc.T("без вопроса") : Loc.T("с подтверждением");
                return $"{name} — {mode}";
            })
            .ToList();

        SettingsRemoteAccessSummaryTextBlock.Text = granted.Count == 0
            ? Loc.T("Никому — разрешение выдаётся в карточке контакта.")
            : Loc.F("Разрешено контактам: {0}. Забрать у одного — в его карточке.", granted.Count);
        // Nothing to revoke — no button (a grey one only asked why).
        SettingsRevokeAllRemoteAccessButton.Visibility = granted.Count > 0 ? Microsoft.UI.Xaml.Visibility.Visible : Microsoft.UI.Xaml.Visibility.Collapsed;
    }

    private void OnRevokeAllRemoteAccessClicked(object sender, Microsoft.UI.Xaml.RoutedEventArgs e)
    {
        int revoked = 0;
        try
        {
            foreach (ContactRemoteAccessRecord record in rustBridge.ListContactRemoteAccess().Where(r => r.GrantedMode is not null))
            {
                rustBridge.SetContactRemoteAccessGranted(record.ContactId, null);
                revoked++;
            }

            SettingsRemoteAccessStatusTextBlock.Text = revoked == 0
                ? Loc.T("Нечего отзывать.")
                : Loc.F("Удалённый доступ отозван у всех ({0}).", revoked);
        }
        catch (Exception ex)
        {
            SettingsRemoteAccessStatusTextBlock.Text = Loc.F("Не удалось отозвать доступ: {0}", NormalizeUserError(ex));
        }

        RenderRemoteAccessSettings();
        // The open contact card, if any, reflects the change too.
        RenderSelectedContactRemoteAccessIfSelected();
    }

    private void RenderSelectedContactRemoteAccessIfSelected()
    {
        if (selectedContactCard is not null)
        {
            RenderSelectedContactRemoteAccess();
        }
    }
}
