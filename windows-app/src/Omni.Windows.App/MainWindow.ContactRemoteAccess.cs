using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// Remote access, owner side (docs/decisions/remote-access-for-contacts.md): the "Удалённый доступ"
// block in the contact card. It only edits the per-contact grant — who may control this computer and
// in which mode, behind a warning (what the contact gets and does not; an extra acknowledgement for
// "without a question"). Starting a session is a separate affordance; nothing here captures input.
public sealed partial class MainWindow
{
    // Set while we populate the controls from state, so the Toggled/Checked handlers don't fire back
    // into the core on our own writes.
    private bool suppressRemoteAccessEvents;

    private const string RemoteAccessModeAsk = "ask";
    private const string RemoteAccessModeUnattended = "unattended";
    private const string RemoteAccessLevelLimited = "limited";
    private const string RemoteAccessLevelFull = "full";

    /// Under the level choice: what the chosen level lets the contact do here.
    internal static string BuildRemoteAccessLevelHint(bool full) => full
        ? Loc.T("Как будто вы сами за компьютером: и Omni на этом компьютере, и окна администратора — после подтверждения в начале сеанса.")
        : Loc.T("Без окон администратора и без Omni на этом компьютере: через него нельзя выдать себе больше прав.");

    private void OnContactRemoteAccessLevelChanged(object sender, RoutedEventArgs e)
    {
        if (suppressRemoteAccessEvents || selectedContactCard is null || !ContactRemoteAccessToggle.IsOn)
        {
            return;
        }

        if (ContactRemoteAccessFullRadio.IsChecked == true)
        {
            _ = RaiseRemoteAccessToFullAsync(selectedContactCard.Contact.ContactId);
            return;
        }

        ApplyRemoteAccessLevel(selectedContactCard.Contact.ContactId, RemoteAccessLevelLimited);
    }

    /// Full access is for the owner at this computer: the system's elevation prompt confirms it
    /// (docs/decisions/remote-control-v2.md §1). Declined or failed, nothing changes.
    private async Task RaiseRemoteAccessToFullAsync(string contactId)
    {
        ContactManagementStatusTextBlock.Text = Loc.T("Подтвердите полный доступ в окне Windows.");
        Core.ElevationConsent.Answer answer = await Core.ElevationConsent.AskAsync();
        if (answer == Core.ElevationConsent.Answer.Confirmed && selectedContactCard?.Contact.ContactId == contactId)
        {
            ApplyRemoteAccessLevel(contactId, RemoteAccessLevelFull);
            return;
        }

        ContactManagementStatusTextBlock.Text = answer == Core.ElevationConsent.Answer.Declined
            ? Loc.T("Полный доступ не включён: подтверждение отменено.")
            : Loc.T("Полный доступ не включён: Windows не подтвердила права администратора.");
        RenderSelectedContactRemoteAccess();
    }

    private void ApplyRemoteAccessLevel(string contactId, string level)
    {
        try
        {
            rustBridge.SetContactRemoteAccessLevel(contactId, level);
            ContactManagementStatusTextBlock.Text = level == RemoteAccessLevelFull
                ? Loc.T("Полный доступ включён.")
                : Loc.T("Доступ ограничен.");
        }
        catch (Exception ex)
        {
            ContactManagementStatusTextBlock.Text = Loc.F("Не удалось изменить доступ: {0}", NormalizeUserError(ex));
        }

        RenderSelectedContactRemoteAccess();
    }

    private void RenderSelectedContactRemoteAccess()
    {
        if (selectedContactCard is null)
        {
            return; // the whole detail body is hidden with no selection
        }

        bool verified = string.Equals(selectedContactCard.TrustState, "verified", StringComparison.OrdinalIgnoreCase);
        string contactId = selectedContactCard.Contact.ContactId;
        string name = MainWindowPresentation.ContactTitle(selectedContactCard.Contact);

        Core.ContactRemoteAccessRecord? access = null;
        try
        {
            access = rustBridge.GetContactRemoteAccess(contactId);
        }
        catch (Exception)
        {
            // Reading the setting failed (profile not ready): show it off, let the next render retry.
        }

        string? grantedMode = access?.GrantedMode;
        bool granted = grantedMode is not null;

        suppressRemoteAccessEvents = true;
        try
        {
            // The row names the setting; the switch and the hint under it say its state.
            ContactRemoteAccessTitleTextBlock.Text = Loc.T("Удалённый доступ к этому компьютеру");
            // An unverified contact cannot be granted — an unverified key could be an impostor's. A
            // grant already in place stays visible so it can be turned off.
            ContactRemoteAccessToggle.IsEnabled = verified || granted;
            ContactRemoteAccessToggle.IsOn = granted;
            ContactRemoteAccessModePanel.Visibility = granted ? Visibility.Visible : Visibility.Collapsed;
            ContactRemoteAccessAskRadio.IsChecked = grantedMode != RemoteAccessModeUnattended;
            ContactRemoteAccessUnattendedRadio.IsChecked = grantedMode == RemoteAccessModeUnattended;
            bool full = access?.GrantedLevel == RemoteAccessLevelFull;
            ContactRemoteAccessLimitedRadio.IsChecked = !full;
            ContactRemoteAccessFullRadio.IsChecked = full;
            ContactRemoteAccessLevelHintTextBlock.Text = BuildRemoteAccessLevelHint(full);
            ContactRemoteAccessHintTextBlock.Text = BuildRemoteAccessHint(verified, access, name);
            string? received = BuildRemoteAccessReceivedText(name, access?.Received);
            ContactRemoteAccessReceivedTextBlock.Text = received ?? string.Empty;
            ContactRemoteAccessReceivedTextBlock.Visibility = received is null ? Visibility.Collapsed : Visibility.Visible;
            string? lastSession = BuildLastSessionText(access?.LastSessionAtUnixMs, DateTimeOffset.Now);
            ContactRemoteAccessLastSessionTextBlock.Text = lastSession ?? string.Empty;
            ContactRemoteAccessLastSessionTextBlock.Visibility = lastSession is null ? Visibility.Collapsed : Visibility.Visible;
        }
        finally
        {
            suppressRemoteAccessEvents = false;
        }

        RenderRemoteControlAffordance(StartSelectedContactRemoteControlButton, selectedContactCard.Contact);
    }

    internal static string BuildRemoteAccessHint(bool verified, Core.ContactRemoteAccessRecord? access, string? name = null)
    {
        if (!verified && (access?.GrantedMode is null))
        {
            return Loc.T("Чтобы разрешить управление, сначала проверьте контакт в разделе «Безопасность».");
        }

        if (access?.GrantedMode == RemoteAccessModeUnattended)
        {
            return Loc.T("Контакт может подключиться без вопроса, в том числе когда вас нет рядом.");
        }

        if (access?.GrantedMode == RemoteAccessModeAsk)
        {
            return Loc.T("Каждое подключение нужно будет подтвердить на этом компьютере.");
        }

        return Loc.F("Выключено: «{0}» не может управлять этим компьютером.", name ?? Loc.T("контакт"));
    }

    /// The other direction: this contact lets us control ITS computers. Null when it does not.
    internal static string? BuildRemoteAccessReceivedText(string name, IReadOnlyList<Core.RemoteComputer>? computers)
    {
        if (computers is not { Count: > 0 })
        {
            return null;
        }

        static string How(Core.RemoteComputer computer) =>
            computer.Mode == RemoteAccessModeUnattended ? Loc.T("без вопроса") : Loc.T("с подтверждением каждый раз");
        if (computers.Count > 1)
        {
            return Loc.F("«{0}» разрешил вам управлять компьютерами: {1}.", name,
                string.Join(", ", computers.Select(computer => $"{computer.Name} ({How(computer)})")));
        }

        string how = How(computers[0]);
        string now = computers[0].Reachable
            ? Loc.T("Нажмите «Управлять компьютером», чтобы подключиться.")
            : Loc.T("Сейчас он не в сети — подключиться можно, когда появится.");
        return Loc.F("«{0}» разрешил вам управлять своим компьютером ({1}). {2}", name, how, now);
    }

    /// «Последний сеанс: сегодня в 14:02» — either direction. Null when there was none.
    internal static string? BuildLastSessionText(long? lastSessionUnixMs, DateTimeOffset now)
    {
        if (lastSessionUnixMs is not long ms)
        {
            return null;
        }

        DateTimeOffset at = DateTimeOffset.FromUnixTimeMilliseconds(ms).ToOffset(now.Offset);
        string when = at.Date == now.Date
            ? Loc.F("сегодня в {0:HH:mm}", at)
            : at.Date == now.Date.AddDays(-1) ? Loc.F("вчера в {0:HH:mm}", at) : Loc.F("{0:dd.MM.yyyy} в {1:HH:mm}", at, at);
        return Loc.F("Последний сеанс: {0}", when);
    }

    private void OnContactRemoteAccessToggled(object sender, RoutedEventArgs e)
    {
        if (suppressRemoteAccessEvents || selectedContactCard is null)
        {
            return;
        }

        if (!ContactRemoteAccessToggle.IsOn)
        {
            ApplyRemoteAccessGrant(null); // turning off is never asked about
            return;
        }

        // Turning on keeps the current mode choice, defaulting to the safer "ask" — and goes through
        // the warning first.
        string mode = ContactRemoteAccessUnattendedRadio.IsChecked == true ? RemoteAccessModeUnattended : RemoteAccessModeAsk;
        _ = ConfirmThenApplyRemoteAccessGrantAsync(mode);
    }

    private void OnContactRemoteAccessModeChanged(object sender, RoutedEventArgs e)
    {
        if (suppressRemoteAccessEvents || selectedContactCard is null || !ContactRemoteAccessToggle.IsOn)
        {
            return;
        }

        if (ContactRemoteAccessUnattendedRadio.IsChecked == true)
        {
            _ = ConfirmThenApplyRemoteAccessGrantAsync(RemoteAccessModeUnattended); // a step up: warn again
            return;
        }

        ApplyRemoteAccessGrant(RemoteAccessModeAsk);
    }

    // The warning before access is given (or raised to "without a question"). Declined or dismissed,
    // nothing changes and the controls snap back to the stored state.
    private async Task ConfirmThenApplyRemoteAccessGrantAsync(string mode)
    {
        if (selectedContactCard is null)
        {
            return;
        }

        string contactId = selectedContactCard.Contact.ContactId;
        bool unattended = mode == RemoteAccessModeUnattended;
        RemoteAccessWarning warning = BuildRemoteAccessWarning(MainWindowPresentation.ContactTitle(selectedContactCard.Contact), unattended);
        var body = new StackPanel { Spacing = 8 };
        foreach (string paragraph in warning.Paragraphs)
        {
            body.Children.Add(new TextBlock { Text = paragraph, TextWrapping = TextWrapping.WrapWholeWords });
        }

        ContentDialog dialog = new()
        {
            Title = warning.Title,
            Content = body,
            PrimaryButtonText = Loc.T("Разрешить"),
            CloseButtonText = Loc.T("Отмена"),
            DefaultButton = ContentDialogButton.Close,
            XamlRoot = Content.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
        };
        if (warning.Acknowledgement is not null)
        {
            var acknowledge = new CheckBox { Content = warning.Acknowledgement };
            dialog.IsPrimaryButtonEnabled = false;
            acknowledge.Checked += (_, _) => dialog.IsPrimaryButtonEnabled = true;
            acknowledge.Unchecked += (_, _) => dialog.IsPrimaryButtonEnabled = false;
            body.Children.Add(acknowledge);
        }

        bool confirmed;
        try
        {
            confirmed = await dialog.ShowAsync() == ContentDialogResult.Primary;
        }
        catch (Exception)
        {
            confirmed = false; // another dialog was open: treat as not confirmed, nothing granted
        }

        // The selection may have moved while the dialog was up; grant only to the contact it named.
        if (confirmed && selectedContactCard?.Contact.ContactId == contactId)
        {
            ApplyRemoteAccessGrant(mode);
        }
        else
        {
            RenderSelectedContactRemoteAccess();
        }
    }

    internal sealed record RemoteAccessWarning(string Title, IReadOnlyList<string> Paragraphs, string? Acknowledgement);

    internal static RemoteAccessWarning BuildRemoteAccessWarning(string name, bool unattended)
    {
        var paragraphs = new List<string>
        {
            Loc.F("«{0}» сможет видеть весь экран этого компьютера и управлять мышью и клавиатурой — всё, что здесь открыто.", name),
            Loc.T("Сначала доступ ограниченный: окна, запущенные от администратора, и сам Omni на этом компьютере ему недоступны. Полный доступ включается отдельно, с подтверждением Windows. Экран блокировки недоступен в любом случае."),
            unattended
                ? Loc.T("Подключение начнётся без вопроса. Пока идёт сеанс, поверх всех окон будет плашка «Остановить».")
                : Loc.T("Каждое подключение нужно будет подтвердить здесь. Пока идёт сеанс, поверх всех окон будет плашка «Остановить»."),
            Loc.T("Отключить можно в любой момент — здесь же или в Настройках («Отозвать у всех»)."),
        };
        return new RemoteAccessWarning(
            unattended ? Loc.F("Разрешить «{0}» подключаться без вопроса?", name) : Loc.F("Разрешить «{0}» управлять этим компьютером?", name),
            paragraphs,
            unattended ? Loc.F("Я понимаю, что «{0}» сможет подключиться, когда меня нет рядом", name) : null);
    }

    private void ApplyRemoteAccessGrant(string? mode)
    {
        if (selectedContactCard is null)
        {
            return;
        }

        try
        {
            rustBridge.SetContactRemoteAccessGranted(selectedContactCard.Contact.ContactId, mode);
            ContactManagementStatusTextBlock.Text = mode is null
                ? Loc.T("Удалённый доступ отключён.")
                : Loc.T("Удалённый доступ разрешён.");
            if (mode is not null)
            {
                _ = OfferBackgroundModeAfterGrantAsync(MainWindowPresentation.ContactTitle(selectedContactCard.Contact));
            }
        }
        catch (Exception ex)
        {
            ContactManagementStatusTextBlock.Text = Loc.F("Не удалось изменить удалённый доступ: {0}", NormalizeUserError(ex));
        }

        RenderSelectedContactRemoteAccess();
    }
}
