using System.Collections.Generic;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Chats;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.ViewModels;
using Windows.Foundation;

namespace Omni.Windows.App;

// Chat header summary: builds the per-dialog header (identity, presence dot, trust/session
// state) from the header refresh payload, plus end-session / selection-fallback helpers.
// Partial of MainWindow split from MainWindow.Chats.cs; same class, identical IL, no behaviour change.
public sealed partial class MainWindow
{
    private void RefreshChatHeaderSummary()
    {
        string? dialogKey = GetResolvedCurrentDialogKey();
        if (string.IsNullOrWhiteSpace(dialogKey))
        {
            ClearChatHeaderSummaryState();
            return;
        }

        try
        {
            ChatHeaderRefreshPayload? payload = chatRefreshService.FetchHeader(
                rustBridge,
                dialogKey,
                CancellationToken.None);
            if (payload is null)
            {
                return;
            }

            ApplyChatHeaderRefreshPayload(payload);
        }
        catch (Exception ex)
        {
            ApplyChatHeaderRefreshFailure(ex);
        }
    }

    /// The header read OFF the UI thread (a section switch: the read took ~350 ms and froze the switch),
    /// applied only if the same dialog is still open.
    private async void RefreshChatHeaderSummaryAsync()
    {
        string? dialogKey = GetResolvedCurrentDialogKey();
        if (string.IsNullOrWhiteSpace(dialogKey))
        {
            ClearChatHeaderSummaryState();
            return;
        }

        try
        {
            ChatHeaderRefreshPayload? payload = await System.Threading.Tasks.Task.Run(() =>
            {
                ChatHeaderRefreshPayload? read = chatRefreshService.FetchHeader(rustBridge, dialogKey, CancellationToken.None);
                ReadMeshConnectionState();
                return read;
            });
            if (payload is not null && GetResolvedCurrentDialogKey() == dialogKey)
            {
                ApplyChatHeaderRefreshPayload(payload);
            }
        }
        catch (Exception ex)
        {
            if (GetResolvedCurrentDialogKey() == dialogKey)
            {
                ApplyChatHeaderRefreshFailure(ex);
            }
        }
    }

    private void ClearChatHeaderSummaryState()
    {
        WithSelectionSyncSuppressed(ref suppressChatSelectionSync, () =>
        {
            ChatsListView.SelectedItem = null;
        });

        currentChatHeaderSummary = null;
        currentChatSecuritySummary = null;
        currentChatSessionSummary = null;
        currentChatCallSummary = null;
        ApplyAvatarVisual(
            ChatIdentityAvatarImage,
            ChatIdentityAvatarTextBlock,
            null,
            "?",
            loadingRing: ChatIdentityAvatarLoadingRing,
            isLoading: false,
            versionToken: null);
        ApplyPresenceDot(ChatHeaderPresenceDotBorder, ChatHeaderPresenceDotEllipse, null);
        lastRenderedChatHeaderSignature = string.Empty;
        // No dialog selected → hide the whole peer header + trust/status bar so the empty
        // detail pane shows a single centered prompt, not a fake "?" avatar + "Не проверен"
        // badge + "диалог не выбран" status all repeating "nothing is selected".
        ChatHeaderGrid.Visibility = Visibility.Collapsed;
        // Nor a message box with nothing to send it to.
        ChatComposerBorder.Visibility = Visibility.Collapsed;
        ChatHeaderStatusBarBorder.Visibility = Visibility.Collapsed;
        ChatIdentityTitleTextBlock.Text = Loc.T("Диалог");
        ChatIdentitySubtitleTextBlock.Text = Loc.T("Выберите контакт слева или отправьте запрос.");
        ChatConnectionStatusTextBlock.Text = Loc.T("Статус: диалог не выбран");
        ChatTrustWarningTextBlock.Text = string.Empty;
        ChatTrustWarningTextBlock.Visibility = Visibility.Collapsed;
        ChatSessionInfoBorder.Visibility = Visibility.Collapsed;
        ChatSessionStateTextBlock.Text = Loc.T("Сессия: ожидание");
        ChatSessionLatencyTextBlock.Text = Loc.T("Пинг: — • Keepalive: —");
        ChatSessionNetworkTextBlock.Text = Loc.T("Сеть: — • Endpoint: —");
        endChatSessionMenuItem.IsEnabled = false;
        DeleteChatContactButton.Visibility = Visibility.Collapsed;
        ChatSecuritySummaryTextBlock.Text = Loc.T("Сведения о шифровании появятся после выбора или запуска диалога.");
        SecurityDiagnosticsTextBlock.Text = Loc.T("Сводка безопасности для текущего диалога недоступна.");
        PrekeyBundleStatusTextBlock.Text = Loc.T("Статус: диалог не выбран");
        RenderCurrentChatCallSummary();
        UpdateCurrentPeerText();
        MessagesListView.Visibility = Visibility.Collapsed;
        MessagesEmptyStateTitleTextBlock.Text = ChatPresentationText.BuildTranscriptSelectionHeading(chatThreadItems.Count > 0);
        MessagesEmptyStateTextBlock.Text = ChatPresentationText.BuildTranscriptChatSelectionPrompt(chatThreadItems.Count > 0);
        MessagesEmptyStateBorder.Visibility = Visibility.Visible;
    }
    private void ApplyChatHeaderRefreshPayload(ChatHeaderRefreshPayload payload)
    {
        if (!string.Equals(windowState.CurrentPeerKey, payload.DialogKey, StringComparison.Ordinal))
        {
            chatTexts.Renamed(windowState.CurrentPeerKey, payload.DialogKey);
            unsentRecordings.Renamed(windowState.CurrentPeerKey, payload.DialogKey);
            windowState.CurrentPeerKey = payload.DialogKey;
        }
        if (!string.Equals(windowState.CurrentTransportPeerKey, payload.DialogKey, StringComparison.Ordinal))
        {
            windowState.CurrentTransportPeerKey = payload.DialogKey;
        }

        string signature = ChatHeaderSignature.Build(
            payload.HeaderSummary,
            payload.SecuritySummary,
            payload.SessionSummary,
            payload.CallSummary);
        if (string.Equals(signature, lastRenderedChatHeaderSignature, StringComparison.Ordinal))
        {
            RenderChatRemoteControlAffordance(); // online state moves without the header changing
            currentChatSessionSummary = payload.SessionSummary;
            currentChatCallSummary = ResolveDisplayedChatCallSummary(payload.DialogKey, payload.CallSummary);
            RenderChatSessionSummary(currentChatSessionSummary);
            RenderCurrentChatCallSummary();
            endChatSessionMenuItem.IsEnabled = CanEndCurrentChatSession();
            return;
        }

        currentChatHeaderSummary = payload.HeaderSummary;
        currentChatSecuritySummary = payload.SecuritySummary;
        currentChatSessionSummary = payload.SessionSummary;
        currentChatCallSummary = ResolveDisplayedChatCallSummary(payload.DialogKey, payload.CallSummary);
        ApplyAvatarVisual(
            ChatIdentityAvatarImage,
            ChatIdentityAvatarTextBlock,
            payload.HeaderSummary.ContactCard?.Contact.PublicAvatarImagePath,
            MainWindowPresentation.BuildAvatarText(payload.HeaderSummary.ContactCard?.Contact is { } named
                ? MainWindowPresentation.ContactTitle(named)
                : Loc.Core(payload.HeaderSummary.Title)),
            loadingRing: ChatIdentityAvatarLoadingRing,
            isLoading: payload.HeaderSummary.ContactCard?.Contact is not null &&
                !string.IsNullOrWhiteSpace(payload.HeaderSummary.ContactCard.Contact.PublicAvatarPendingHashHex),
            versionToken: BuildContactAvatarVersionToken(payload.HeaderSummary.ContactCard?.Contact),
            circle: ChatIdentityAvatarCircle,
            colorSeed: payload.HeaderSummary.ContactCard?.Contact is { } seeded
                ? MainWindowPresentation.AvatarSeed(seeded)
                : payload.DialogKey);
        transcriptPeer.Set(
            ChatIdentityAvatarTextBlock.Text,
            ChatIdentityAvatarImage.Source,
            payload.HeaderSummary.ContactCard?.Contact is { } peer ? MainWindowPresentation.AvatarSeed(peer) : payload.DialogKey);
        // Точку и слово присутствия считаем ОДИН раз и вместе: они — две проекции одного решения.
        // Раньше слово приходило из Rust'а (из объявленного присутствия), а точка рисовалась здесь
        // (из живого линка), и на экране «В сети» стояло рядом с оранжевой точкой.
        ContactPresenceDotKind headerPresenceKind = ApplyPresenceDot(
            ChatHeaderPresenceDotBorder,
            ChatHeaderPresenceDotEllipse,
            payload.HeaderSummary.ContactCard?.Contact);
        // A dialog is selected → reveal the peer header + trust/status bar (collapsed in the
        // no-selection empty state by ClearChatHeaderSummaryState).
        ChatHeaderGrid.Visibility = Visibility.Visible;
        ChatComposerBorder.Visibility = Visibility.Visible;
        ChatHeaderStatusBarBorder.Visibility = Visibility.Visible;
        RenderChatRemoteControlAffordance();
        ChatIdentityTitleTextBlock.Text = payload.HeaderSummary.ContactCard?.Contact is { } titled
            ? MainWindowPresentation.ContactTitle(titled)
            : Loc.Core(currentChatHeaderSummary.Title);
        // ONE status in the header (owner, 2026-10-10): the line under the name says "В сети ·
        // напрямую · QUIC" itself (route and transport: the owner wants to see QUIC vs TCP at a
        // glance), and the separate status line only appears when there is no link — then it
        // carries the reason. Trust is said there too, and only as an alarm ("· идентичность
        // изменилась"); "Never met" is the presence word itself. A "Проверен" chip on every
        // working chat said nothing.
        (string? routeWords, string? linkLine, bool online) =
            DescribeHeaderLink(currentChatHeaderSummary.ContactCard?.Contact.RemoteAccountId);
        string subtitle = ComposeChatHeaderSubtitle(
            Loc.Core(currentChatHeaderSummary.Subtitle),
            payload.HeaderSummary.ContactCard?.Contact,
            headerPresenceKind);
        if (online && routeWords is not null)
        {
            subtitle = $"{subtitle} · {routeWords}";
        }

        // No link: the line under the name says why and what happens («Ищу собеседника в сети…»), in
        // place of a bare «Офлайн» over a separate status strip (docs/decisions/omni-app-ux.md §4:
        // the connection status lives in the header; owner, 2026-11-03: «строку со статусом можно и
        // выше перенести»).
        if (!online && !string.IsNullOrWhiteSpace(linkLine))
        {
            subtitle = linkLine.TrimStart('⏳', ' ');
        }

        string? trustWords = DescribeHeaderTrustProblem(currentChatHeaderSummary.ContactCard?.TrustState);
        ChatIdentitySubtitleTextBlock.Text = trustWords is null ? subtitle : $"{subtitle} · {trustWords}";
        ToolTipService.SetToolTip(ChatIdentitySubtitleTextBlock, linkLine);
        string connectionSecurityStatus =
            MainWindowPresentation.BuildChatConnectionStatus(currentChatSecuritySummary, currentChatHeaderSummary.ContactCard);
        // Prefer the honest transport link-state (direct / via-relay / searching / cannot-reach
        // [reason]) for the current contact; fall back to the security/session-derived status when
        // there's no resolvable contact. See docs/decisions/omni-network-model.md.
        ChatConnectionStatusTextBlock.Text = linkLine ?? connectionSecurityStatus;
        // Said in the header now; the strip under it is for trust warnings only.
        ChatConnectionStatusTextBlock.Visibility = Visibility.Collapsed;
        // "Подключиться" — the explicit twin of the auto reconnect-on-open nudge. Shown only when
        // this is an approved contact with a remote account that has no live mesh link right now
        // (offline / still searching), so the user can force an immediate rendezvous re-find instead
        // of waiting for the periodic sweep. Auto-reconnect still runs regardless; this is control +
        // visibility, and it self-hides once the link comes up (linked contacts don't show it).
        UpdateReconnectButtonVisibility();
        string? warningText = currentChatHeaderSummary.ContactCard is null
            ? Loc.T("Чтобы отправлять сообщения, добавьте или привяжите контакт в разделе «Контакты».")
            : string.Equals(currentChatHeaderSummary.ContactCard.Contact.RelationshipState, "declined", StringComparison.OrdinalIgnoreCase)
                ? Loc.T("Контакт отклонён. Повторные запросы будут игнорироваться, пока вы не примете решение заново.")
                : string.Equals(currentChatHeaderSummary.ContactCard.Contact.RelationshipState, "pending", StringComparison.OrdinalIgnoreCase)
                    ? Loc.T("Запрос на добавление ещё не решён. Пока можно только принять или отклонить контакт.")
                    : currentChatHeaderSummary.ContactCard.Contact.RemoteAccountId is null
                        ? Loc.T("Контакт ещё не подтверждён. Проверку можно завершить позже.")
                        : null;
        if (IsCurrentChatAwaitingFirstConnection())
        {
            warningText = Loc.T("Контакт сохранён — ждём, когда он появится в сети.");
        }
        ChatTrustWarningTextBlock.Text = warningText ?? string.Empty;
        ChatTrustWarningTextBlock.Visibility = string.IsNullOrWhiteSpace(warningText)
            ? Visibility.Collapsed
            : Visibility.Visible;
        UpdateChatStatusBarVisibility();
        RenderChatSessionSummary(currentChatSessionSummary);
        RenderCurrentChatCallSummary();
        endChatSessionMenuItem.IsEnabled = CanEndCurrentChatSession();
        DeleteChatContactButton.Visibility = currentChatHeaderSummary.ContactCard is null
            ? Visibility.Collapsed
            : Visibility.Visible;
        ChatHeaderProfileButton.IsHitTestVisible = currentChatHeaderSummary.ContactCard is not null;
        ChatSecuritySummaryTextBlock.Text =
            MainWindowPresentation.BuildChatSecuritySummary(currentChatSecuritySummary, currentChatHeaderSummary.ContactCard);
        SecurityDiagnosticsTextBlock.Text =
            MainWindowPresentation.BuildSecurityDiagnostics(currentChatSecuritySummary, currentChatHeaderSummary.ContactCard);
        PrekeyBundleStatusTextBlock.Text = connectionSecurityStatus;
        UpdateCurrentPeerText();
        lastRenderedChatHeaderSignature = signature;
    }

    // Honest per-contact transport link-state for the chat header — fetched from the connection-
    // state DTO (Rust = truth). `RouteWords` is the part for the subtitle ("напрямую · QUIC" / "через
    // релей · TCP"), `LinkLine` the full line (transport included), `Online` whether there is a live link.
    // Nulls when there's no resolvable contact / mesh not started / transient: the caller falls back
    // to the security-derived status.
    private (string? RouteWords, string? LinkLine, bool Online) DescribeHeaderLink(string? remoteAccountId)
    {
        if (string.IsNullOrWhiteSpace(remoteAccountId))
        {
            return (null, null, false);
        }

        try
        {
            MeshConnectionStateDto state = MeshStateForScreen();
            ContactConnectionDto? contact = state.Contacts
                .FirstOrDefault(c => string.Equals(c.AccountId, remoteAccountId, StringComparison.Ordinal));
            if (contact is null)
            {
                return (null, null, false);
            }

            string formatted = FormatContactLinkState(contact, state.Node.Kind);
            string? route = DescribeRoute(contact);
            return (route, string.IsNullOrEmpty(formatted) ? null : formatted, route is not null);
        }
        catch
        {
            return (null, null, false); // mesh not started / transient
        }
    }

    // The header's trust word: only an alarm (the key changed, re-verify). "Never met" is already
    // the presence word for a contact without a verified session, and a plain "не проверен" beside
    // every working chat would be noise again (owner, 2026-10-10).
    private static string? DescribeHeaderTrustProblem(string? trustState)
        => trustState?.ToLowerInvariant() switch
        {
            "reverifyneeded" or "reverify_needed" or "identitychanged" or "identity_changed"
                => MainWindowPresentation.MapTrustState(trustState).ToLowerInvariant(),
            _ => null,
        };

    // Map a contact's link-state DTO to a short, honest chat-header line. Trust (`Verified`/has_met)
    // is orthogonal to the link, surfaced as a "не проверен" suffix on a live link (TM-012).
    private static string FormatContactLinkState(ContactConnectionDto contact, string nodeKind)
    {
        string unverified = contact.Verified ? string.Empty : Loc.T(" · 🛡 не проверен");
        string? route = DescribeRoute(contact);
        return contact.Link switch
        {
            "online_direct" => Loc.F("● В сети, {0}{1}", route, unverified),
            "online_via_relay" => Loc.F("◐ В сети, {0}{1}", route, unverified),
            "searching" => FormatSearchingStage(nodeKind),
            "will_deliver_later" => Loc.T("✉ Доставлю, когда появится"),
            "cannot_reach" => contact.CannotReachReason == "no_common_address_family"
                ? $"⚠ {MainWindowPresentation.FormatAddressFamilyGap(contact.AddressFamilyGap)}"
                : $"⚠ {FormatCannotReachReason(contact.CannotReachReason)}",
            _ => string.Empty,
        };
    }

    // How a live link goes, in the glossary's two words (docs/glossary.md, «Что видит пользователь»):
    // the path — «напрямую», «через «имя узла»» (or «через другой узел»), «в локальной сети» — and the transport of our first hop,
    // «QUIC» or «TCP». A LAN link is found by mDNS and rides QUIC, so LAN is a path, not a transport.
    // Null when there is no live link.
    private static string? DescribeRoute(ContactConnectionDto contact)
    {
        string path;
        string? transport;
        switch (contact.Link, contact.Transport)
        {
            case ("online_direct", "lan"):
                path = Loc.T("в локальной сети");
                transport = "QUIC";
                break;
            case ("online_direct", _):
                path = Loc.T("напрямую");
                transport = FormatTransport(contact.Transport);
                break;
            case ("online_via_relay", _):
                path = contact.RelayVia is { Length: > 0 } via ? Loc.F("через «{0}»", via) : Loc.T("через другой узел");
                transport = FormatTransport(contact.Transport);
                break;
            default:
                return null;
        }

        return transport is null ? path : $"{path} · {transport}";
    }

    private static string? FormatTransport(string? transport) => transport switch
    {
        "quic" => "QUIC",
        "tcp" => "TCP",
        _ => null,
    };

    // The account-ids we hold a LIVE mesh link to right now (online_direct / online_via_relay), from
    // the honest connection-state DTO. The presence dot uses this as the single source of "online"
    // (green — direct, blue — through other nodes) — so the dot can't say green while the link is actually down (a peer that went offline).
    // One FFI read per render; empty on any error (mesh not started / transient).
    private Dictionary<string, ContactPresenceDotKind> CurrentlyLinkedAccounts() => LinkedAccountsOf(CurrentMeshContacts());

    private static Dictionary<string, ContactPresenceDotKind> LinkedAccountsOf(IReadOnlyDictionary<string, ContactConnectionDto> contacts)
        => contacts.Values
            .Where(c => c.Link is "online_direct" or "online_via_relay")
            .ToDictionary(
                c => c.AccountId,
                c => c.Link is "online_direct" ? ContactPresenceDotKind.Live : ContactPresenceDotKind.Routed,
                StringComparer.Ordinal);

    // Every contact's connection state by account id — one FFI read; empty on any error, as above.
    private Dictionary<string, ContactConnectionDto> CurrentMeshContacts()
    {
        try
        {
            Dictionary<string, ContactConnectionDto> byAccount = new(StringComparer.Ordinal);
            foreach (ContactConnectionDto contact in MeshStateForScreen().Contacts)
            {
                byAccount[contact.AccountId] = contact;
            }
            return byAccount;
        }
        catch
        {
            return new Dictionary<string, ContactConnectionDto>(StringComparer.Ordinal);
        }
    }

    // Show the "Подключиться" button only for an approved contact (has a remote account) that has NO
    // live mesh link right now — i.e. offline / still searching. A linked contact needs no button;
    // a pending/declined/unverified one can't be dialed yet. The auto reconnect-on-open nudge already
    // fired; this is the explicit, visible control for the same core action (rendezvous re-find).
    private void UpdateReconnectButtonVisibility()
    {
        string? accountId = currentChatHeaderSummary?.ContactCard?.Contact.RemoteAccountId;
        bool approved = string.Equals(
            currentChatHeaderSummary?.ContactCard?.Contact.RelationshipState,
            "approved",
            StringComparison.OrdinalIgnoreCase);
        bool linked = !string.IsNullOrWhiteSpace(accountId)
            && CurrentlyLinkedAccounts().ContainsKey(accountId);
        ReconnectContactButton.Visibility = approved && !string.IsNullOrWhiteSpace(accountId) && !linked
            ? Visibility.Visible
            : Visibility.Collapsed;
        UpdateChatStatusBarVisibility();
    }

    // The bar under the header is for trouble only (a warning; «Подключиться» is in the header): a
    // working chat shows none of it, not an empty strip with a rule.
    private void UpdateChatStatusBarVisibility()
    {
        bool any = ChatConnectionStatusTextBlock.Visibility == Visibility.Visible
            || ChatTrustWarningTextBlock.Visibility == Visibility.Visible;
        ChatHeaderStatusBarBorder.Visibility = ChatHeaderGrid.Visibility == Visibility.Visible && any
            ? Visibility.Visible
            : Visibility.Collapsed;
    }

    // Honest "how the connection is happening right now" for the searching state — derived from this
    // node's own connectivity (Rust = truth). There's no per-rung live trace yet (that needs dial-
    // ladder instrumentation), so this names what the autoconnect worker is actually doing at this
    // stage instead of a bare "ищу".
    private static string FormatSearchingStage(string nodeKind) => nodeKind switch
    {
        "not_started" => Loc.T("⏳ Сеть не запущена"),
        "isolated" => Loc.T("⏳ Нет сети — ищу в локальной сети…"),
        "connecting" => Loc.T("⏳ Подключаюсь к сети…"),
        // online (reachable or behind NAT): announce + rendezvous is the live mechanism.
        // How (announces, the rendezvous beacon) is the trace under «Подробнее», not the status.
        _ => Loc.T("⏳ Ищу собеседника в сети…"),
    };

    // Contact-card connection (maintainers, 2026-10-10: «карточка — один статус»). The line under the name
    // is the chat header's: "В сети · напрямую · QUIC", or the relationship / the reason there is no
    // link. The rest — the full link line and the Tier-2 journey (how it is connecting, where it
    // stalled) — waits under «Подробнее о соединении». Only an actionable warning (no courier in
    // common) stays in plain sight. One DTO fetch (cheap, in-memory read-model).
    private void RefreshSelectedContactConnection(long nowUnixMs)
    {
        ContactSnapshot? selected = selectedContactCard?.Contact;
        Dictionary<string, ContactConnectionDto> connections = selected is null ? [] : CurrentMeshContacts();
        SelectedContactSubtitleTextBlock.Text = selected is null
            ? contactItems.Count == 0 ? Loc.T("Добавьте первого — по приглашению или Omni-ID.") : Loc.T("Слева — все ваши контакты.")
            : MainWindowPresentation.BuildContactStatus(
                selected,
                nowUnixMs,
                LinkedAccountsOf(connections),
                selected.RemoteAccountId is { } selectedAccount ? connections.GetValueOrDefault(selectedAccount) : null);
        SelectedContactConnectionTextBlock.Text = string.Empty;
        SelectedContactConnectionDetailTextBlock.Text = string.Empty;
        SelectedContactConnectionTraceTextBlock.Text = string.Empty;
        selectedContactCouriersToAllow = [];
        string? accountId = selected?.RemoteAccountId;
        try
        {
            if (selected is null || string.IsNullOrWhiteSpace(accountId))
            {
                return;
            }

            MeshConnectionStateDto state = MeshStateForScreen();
            ContactConnectionDto? contact = state.Contacts
                .FirstOrDefault(c => string.Equals(c.AccountId, accountId, StringComparison.Ordinal));
            if (contact is null)
            {
                return;
            }

            string linkLine = FormatContactLinkState(contact, state.Node.Kind);
            string? route = DescribeRoute(contact);
            // Under the name only the status («В сети», «Ещё не встречались»); how we are linked is
            // the «Соединение» row below, as a profile in Telegram keeps the name line short.
            string connection = route is not null
                ? char.ToUpper(route[0]) + route[1..]
                : string.Equals(selected.RelationshipState, "approved", StringComparison.OrdinalIgnoreCase) && !string.IsNullOrEmpty(linkLine)
                    // No link: the reason (searching / will deliver later / cannot reach).
                    ? linkLine.TrimStart('⏳', '✉', '⚠', ' ')
                    : string.Empty;
            SelectedContactConnectionTextBlock.Text = $"{connection}{FormatCourierGap(contact)}".Trim();
            selectedContactCouriersToAllow = contact.CouriersToAllow ?? [];
            SelectedContactConnectionDetailTextBlock.Text = string.IsNullOrEmpty(linkLine) ? string.Empty : Loc.F("Соединение: {0}", linkLine);
            SelectedContactConnectionTraceTextBlock.Text = FormatConnectionTrace(contact.Trace);
        }
        catch
        {
            // Mesh not started / transient — the status stays the relationship one, details blank.
        }
        finally
        {
            SelectedContactAllowCourierButton.Visibility = selectedContactCouriersToAllow.Count > 0 ? Visibility.Visible : Visibility.Collapsed;
            SelectedContactConnectionTextBlock.Visibility = string.IsNullOrEmpty(SelectedContactConnectionTextBlock.Text)
                ? Visibility.Collapsed
                : Visibility.Visible;
            SelectedContactConnectionDetailsExpander.Visibility =
                string.IsNullOrEmpty(SelectedContactConnectionDetailTextBlock.Text) && string.IsNullOrEmpty(SelectedContactConnectionTraceTextBlock.Text)
                    ? Visibility.Collapsed
                    : Visibility.Visible;
            // Nothing to say about the link (no account yet, mesh off): no empty «Соединение» row.
            SelectedContactConnectionRow.Visibility =
                SelectedContactConnectionTextBlock.Visibility == Visibility.Visible
                || SelectedContactConnectionDetailsExpander.Visibility == Visibility.Visible
                    ? Visibility.Visible
                    : Visibility.Collapsed;
        }
    }

    // No courier in common with the contact's device one way or the other: say what it means and what to
    // turn on (docs/decisions/courier-metadata-and-quota.md, step 6).
    private static string FormatCourierGap(ContactConnectionDto contact)
    {
        if (!contact.NoCommonCourier)
        {
            return string.Empty;
        }

        string hint = contact.CouriersToEnable is { Count: > 0 } urls
            ? Loc.T(" Включите в «Настройки → Как вас находят»: ") + string.Join(", ", urls.Select(CourierHost)) + "."
            : contact.CouriersToAllow is { Count: > 0 } theirs
                // V-13: its server learns our address and when we look — so only on a yes.
                ? Loc.T(" Контакт встречается через свой сервер ") + string.Join(", ", theirs.Select(CourierHost))
                    + Loc.T(". Разрешите — и этот сервер увидит ваш адрес и время, когда вы ищете друг друга.")
                : Loc.T(" У вас нет способа встречи, которым пользуется этот контакт.");
        return Loc.T("\n⚠ Нет общего способа встречи с этим контактом — найти друг друга получится, только пока вы уже соединены.") + hint;
    }

    // The servers the open contact's card asks to allow (V-13), as of its last refresh.
    private IReadOnlyList<string> selectedContactCouriersToAllow = [];

    private void OnAllowContactCourierClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            foreach (string url in selectedContactCouriersToAllow)
            {
                rustBridge.AllowContactCourier(url);
            }
        }
        catch (Exception ex)
        {
            ContactManagementStatusTextBlock.Text = Loc.F("Не удалось разрешить сервер: {0}", ex.Message);
        }

        RefreshSelectedContactConnection(DateTimeOffset.UtcNow.ToUnixTimeMilliseconds());
    }

    private static string CourierHost(string url) =>
        url.StartsWith("dht://", StringComparison.Ordinal) ? "Mainline"
        : Uri.TryCreate(url, UriKind.Absolute, out Uri? parsed) ? parsed.Authority : url;

    // The Tier-2 trace as a short multiline journey — each step a bullet with a relative time, newest
    // last. Shows the last few steps so "how it's connecting / where it stalled" reads at a glance.
    private static string FormatConnectionTrace(IReadOnlyList<ConnectionStepDto>? trace)
    {
        if (trace is null || trace.Count == 0)
        {
            return string.Empty;
        }

        long nowMs = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        var lines = new List<string>();
        foreach (ConnectionStepDto step in trace.Skip(Math.Max(0, trace.Count - 4)))
        {
            string icon = step.Status switch
            {
                "ok" => "✓",
                "failed" => "✕",
                "skipped" => "–",
                _ => "•",
            };
            lines.Add($"{icon} {BuildConnectionStepText(step)} · {FormatRelativeTime(nowMs - step.AtMs)}");
        }

        return string.Join("\n", lines);
    }

    private static string BuildConnectionStepText(ConnectionStepDto step)
    {
        string baseText = step.Stage switch
        {
            "lan" => Loc.T("Локальная сеть"),
            "rendezvous" => "Rendezvous",
            "linked" => Loc.T("Соединение установлено"),
            _ => step.Stage,
        };
        return string.IsNullOrWhiteSpace(step.Detail) ? baseText : $"{baseText}: {Loc.Core(step.Detail)}";
    }

    private static string FormatRelativeTime(long deltaMs)
    {
        long sec = Math.Max(0, deltaMs) / 1000;
        if (sec < 5) return Loc.T("сейчас");
        if (sec < 60) return Loc.F("{0}с назад", sec);
        long min = sec / 60;
        if (min < 60) return Loc.F("{0}м назад", min);
        return Loc.F("{0}ч назад", min / 60);
    }

    // Honest "why a connection failed" reason text. `no_route_both_unreachable` IS derived by the
    // core (Phase C: is_symmetric_pair + any_relay_reachable) — the old note claiming otherwise made
    // the banner look impossible while users were seeing it. Still not derived: address_stale,
    // verification_failed.
    private static string FormatCannotReachReason(string? reason) => reason switch
    {
        "peer_offline" => Loc.T("Контакт не в сети — сообщения доставлю позже"),
        "no_route_both_unreachable" => Loc.T("Напрямую не соединиться: у обоих закрытые сети — нужен релей"),
        "rendezvous_disabled" => Loc.T("Режим «только прямое» — обменяйтесь кодом связи"),
        "address_stale" => Loc.T("Адрес устарел, ищу заново…"),
        "not_approved" => Loc.T("Контакт не подтверждён"),
        "verification_failed" => Loc.T("Проверка личности не прошла — возможна подмена"),
        _ => Loc.T("Не удаётся подключиться"),
    };

    // Presence dot overlay on an avatar — mirrors the contact-list dot so you can tell at a
    // glance whether the person is online (green, blue) / recently active (amber). Shared by the
    // chat header and the contact detail card. MapContactPresenceDot gates it to approved + met
    // contacts (local-only / pending / never-met have no online state to show).
    /// <summary>
    /// Красит точку и ВОЗВРАЩАЕТ принятое решение, чтобы подпись рядом рисовалась из него же, а не
    /// из второго независимого расчёта. Пока их было два, они расходились прямо на экране.
    /// </summary>
    private ContactPresenceDotKind ApplyPresenceDot(
        Border dotBorder,
        Microsoft.UI.Xaml.Shapes.Ellipse dotEllipse,
        ContactSnapshot? contact)
    {
        if (contact is null)
        {
            dotBorder.Visibility = Visibility.Collapsed;
            return ContactPresenceDotKind.None;
        }

        ContactPresenceDotKind kind = MainWindowPresentation.MapContactPresenceDotKind(
            contact,
            System.DateTimeOffset.UtcNow.ToUnixTimeMilliseconds(),
            CurrentlyLinkedAccounts());
        (Visibility dotVisibility, Brush dotBrush) = MainWindowPresentation.MapContactPresenceDot(kind);
        dotBorder.Visibility = dotVisibility;
        if (dotVisibility == Visibility.Visible)
        {
            dotEllipse.Fill = dotBrush;
        }

        return kind;
    }

    /// <summary>
    /// Подпись шапки = то, что дало ядро (имя/статус), плюс присутствие, посчитанное ЗДЕСЬ из того
    /// же решения, что и точка. Ядро присутствие больше не пишет: оно знало только объявленное
    /// состояние контакта и про живой линк не знало ничего.
    /// </summary>
    private static string ComposeChatHeaderSubtitle(
        string? coreSubtitle,
        ContactSnapshot? contact,
        ContactPresenceDotKind presenceKind)
    {
        string prefix = (coreSubtitle ?? string.Empty).Trim();
        if (contact is null ||
            !contact.RelationshipState.Equals("approved", StringComparison.OrdinalIgnoreCase))
        {
            return prefix;
        }

        string presence = MainWindowPresentation.MapContactPresenceText(contact, presenceKind);
        return prefix.Length == 0 ? presence : $"{prefix} • {presence}";
    }

    private void ApplyChatHeaderRefreshFailure(Exception ex)
    {
        // A dialog is selected but its header failed to load — keep the header visible so the
        // error message is shown in context (not silently hidden by the empty-state collapse).
        ChatHeaderGrid.Visibility = Visibility.Visible;
        ChatComposerBorder.Visibility = Visibility.Visible;
        ChatHeaderStatusBarBorder.Visibility = Visibility.Visible;
        ChatIdentityTitleTextBlock.Text = Loc.T("Диалог");
        ChatIdentitySubtitleTextBlock.Text = ex.Message;
        ApplyAvatarVisual(
            ChatIdentityAvatarImage,
            ChatIdentityAvatarTextBlock,
            null,
            "?",
            loadingRing: ChatIdentityAvatarLoadingRing,
            isLoading: false,
            versionToken: null);
        ChatConnectionStatusTextBlock.Text = Loc.T("Статус: недоступно");
        ChatConnectionStatusTextBlock.Visibility = Visibility.Visible;
        ChatTrustWarningTextBlock.Text = string.Empty;
        ChatTrustWarningTextBlock.Visibility = Visibility.Collapsed;
        ChatSessionInfoBorder.Visibility = Visibility.Collapsed;
        ChatSessionStateTextBlock.Text = Loc.T("Сессия: ожидание");
        ChatSessionLatencyTextBlock.Text = Loc.T("Пинг: — • Keepalive: —");
        ChatSessionNetworkTextBlock.Text = Loc.T("Сеть: — • Endpoint: —");
        endChatSessionMenuItem.IsEnabled = false;
        DeleteChatContactButton.Visibility = Visibility.Collapsed;
        ChatSecuritySummaryTextBlock.Text = Loc.T("Сведения о шифровании появятся после выбора или запуска диалога.");
        SecurityDiagnosticsTextBlock.Text = Loc.F("Сводка безопасности недоступна: {0}", ex.Message);
        PrekeyBundleStatusTextBlock.Text = Loc.F("Статус: {0}", NormalizeUserError(ex));
        currentChatHeaderSummary = null;
        currentChatSecuritySummary = null;
        currentChatSessionSummary = null;
        currentChatCallSummary = null;
        lastRenderedChatHeaderSignature = string.Empty;
        RenderCurrentChatCallSummary();
        UpdateCurrentPeerText();
    }
    private void RenderChatSessionSummary(ChatSessionSummary? summary)
    {
        if (summary is null)
        {
            ChatSessionInfoBorder.Visibility = Visibility.Collapsed;
            ChatSessionStateTextBlock.Text = Loc.T("Сессия: ожидание");
            ChatSessionLatencyTextBlock.Text = Loc.T("Пинг: — • Keepalive: —");
            ChatSessionNetworkTextBlock.Text = Loc.T("Сеть: — • Endpoint: —");
            return;
        }

        long nowUnixMs = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        IReadOnlyList<NetworkInterfaceSnapshot> inventory = rustBridge.GetLocalNetworkInventory();
        string networkLabel = MainWindowPresentation.BuildChatSessionNetworkLabel(summary, inventory);
        string endpointText = MainWindowPresentation.BuildChatSessionEndpointText(summary);

        ChatSessionInfoBorder.Visibility = Visibility.Visible;
        string? peerDevice = MainWindowPresentation.BuildChatSessionPeerDeviceText(summary, inventory);
        ChatSessionStateTextBlock.Text = Loc.F("Сессия: {0}", MainWindowPresentation.MapChatSessionState(summary.SessionStateValue))
            + (peerDevice is null ? string.Empty : $" • {peerDevice}");
        ChatSessionLatencyTextBlock.Text =
            $"{MainWindowPresentation.BuildChatSessionPingText(summary)} • {MainWindowPresentation.BuildChatSessionKeepaliveText(summary, nowUnixMs)}";
        ChatSessionNetworkTextBlock.Text = Loc.F("Сеть: {0} • {1}", networkLabel, endpointText);
    }

    private bool CanEndCurrentChatSession()
    {
        if (currentChatHeaderSummary?.ContactCard is null || IsCurrentChatAwaitingFirstConnection())
        {
            return false;
        }

        if (!string.Equals(
                currentChatHeaderSummary.ContactCard.Contact.RelationshipState,
                "approved",
                StringComparison.OrdinalIgnoreCase))
        {
            return false;
        }

        if (currentChatSessionSummary is null)
        {
            return false;
        }

        return !string.Equals(currentChatSessionSummary.SessionStateValue, "paused", StringComparison.OrdinalIgnoreCase) &&
               (!string.Equals(currentChatSessionSummary.SessionStateValue, "idle", StringComparison.OrdinalIgnoreCase) ||
                !string.IsNullOrWhiteSpace(currentChatSessionSummary.PeerEndpoint) ||
                !string.IsNullOrWhiteSpace(currentChatSessionSummary.LocalEndpoint) ||
                currentChatSessionSummary.IsOpenLease);
    }

    private ChatThreadListItem? ResolveChatSelectionFallback(string? requestedDialogKey)
    {
        if (string.IsNullOrWhiteSpace(requestedDialogKey))
        {
            return null;
        }

        // The person of the open chat, not the one last looked at on «Контакты»: that one's chat took the
        // place of the open one while its messages stayed on screen.
        string? fallbackContactId = currentChatHeaderSummary is { } header
            ? header.ContactCard?.Contact.ContactId
            : selectedContactCard?.Contact.ContactId ?? windowState.SelectedContactId;
        if (string.IsNullOrWhiteSpace(fallbackContactId))
        {
            return null;
        }

        return chatThreadItems.FirstOrDefault(item =>
            string.Equals(item.ContactId, fallbackContactId, StringComparison.Ordinal));
    }

    private bool IsCurrentChatAwaitingFirstConnection()
    {
        ContactSnapshot? contact = currentChatHeaderSummary?.ContactCard?.Contact;
        return contact is not null &&
               string.Equals(contact.RelationshipState, "approved", StringComparison.OrdinalIgnoreCase) &&
               IsAccountDialogKey(currentChatHeaderSummary?.DialogKey) &&
               string.IsNullOrWhiteSpace(contact.RemoteInstanceId);
    }
}
