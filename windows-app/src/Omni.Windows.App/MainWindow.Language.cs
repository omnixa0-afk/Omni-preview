using Microsoft.UI.Xaml;
using Omni.Windows.App.ViewModels;

namespace Omni.Windows.App;

// The language switched while Omni runs (docs/decisions/languages.md, «Смена на лету»): the XAML
// texts are already put again by Loc (LocTargets); here everything the window builds in code from its
// state is built again. A text set once when a page is made belongs in that page's own method, called
// at creation and from here — `loc.scan` on the test channel lists what is still left in Russian.
public sealed partial class MainWindow
{
    private void InitializeLanguageSwitch()
    {
        Loc.Changed += OnLanguageChanged;
        Closed += (_, _) => Loc.Changed -= OnLanguageChanged;
    }

    private void ReloadTranscriptForLanguage()
    {
        if (string.IsNullOrWhiteSpace(GetResolvedCurrentDialogKey()))
        {
            return;
        }

        messageItems.Clear();
        ClearCurrentChatMessageCache();
        windowState.LastRenderedMessageSignature = string.Empty;
        RefreshMessages(force: true);
    }

    private void OnLanguageChanged()
    {
        LocTargets.PutAgain(this);

        // Before a profile is open there is no state to show: the sign-in pages are XAML only.
        if (windowState.Onboarding.ShellMode != AppShellMode.Authenticated)
        {
            return;
        }

        // Lists: their rows are made from state with the texts of the moment.
        RefreshChatsList(force: true);
        RefreshContactsList(force: true);

        // The open chat and the call. The transcript's rows hold words of the moment (day headers,
        // statuses, file labels): built again from the core, not patched.
        ReloadTranscriptForLanguage();
        UpdateCurrentPeerText();
        RefreshChatHeaderSummary();
        UpdateTranscriptEmptyState();
        RenderCurrentChatCallSummary();
        RenderActiveCallBar();
        RenderIncomingCallBanner();
        RenderChatRemoteControlAffordance();
        UpdateCallSurfaces();
        UpdateControlStates();
        UpdateChatStatusBarVisibility();

        // Header, contact card, settings pages.
        UpdateIdentityHeader();
        UpdateLocalConnectivityStatus();
        RenderSelectedContactCard();
        RenderSelectedContactRemoteAccessIfSelected();
        RenderOwnDevicesSettings();
        RenderPublicRelays();
        RenderRecoverySummary();
        RenderRemoteAccessSettings();
        RefreshPasswordProtectionSummary();
        RefreshTraceLogStatus();
        RefreshTransportStatus();
        RefreshPublicRelayStatus();
        RefreshTcpListenerState();
        RefreshDiscoverabilitySettings();
        RefreshPublishPlansAsync();
        RefreshRendezvousProviders();
        RefreshNetworkNodes();
        RefreshDhtBootstrap();
        RefreshDhtEntryNode();
        RebindCallVideoPreferencePickers();
        RefreshAudioDevicePickers();
        // Filled once, on the first visit to «Звонки»: filled again only if they were.
        if (cameraPickerPopulated)
        {
            cameraPickerPopulated = false;
            EnsureCameraPickerPopulated();
        }

        if (callVideoDevicePickersInitialized)
        {
            callVideoDevicePickersInitialized = false;
            EnsureCallVideoDevicePickersPopulated();
        }
        RefreshQueueDiagnostics();
        RefreshConnectionPrivacySelection();
        RefreshTransportPolicySelection();
        RefreshTlsServerNameSelection();
    }
}
