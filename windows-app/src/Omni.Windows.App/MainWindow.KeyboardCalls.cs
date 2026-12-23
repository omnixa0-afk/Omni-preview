using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation.Peers;
using Microsoft.UI.Xaml.Automation.Provider;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Windows.System;

namespace Omni.Windows.App;

/// <summary>
/// Calls from the keyboard, wherever the focus is: Ctrl+Shift and a letter presses the button on
/// screen that does it (the same as Teams). A ringing call does not take the focus away from what is
/// being typed — Enter in the message box must not answer it — so it is answered by its key.
/// Each key names its buttons in order; the first one that is on screen and enabled is pressed, so the
/// key does what the visible call offers: the 1:1 call screen, its strip when folded, a group call.
/// </summary>
public sealed partial class MainWindow
{
    private static readonly Dictionary<VirtualKey, string[]> CallKeys = new()
    {
        [VirtualKey.A] = ["AcceptIncomingCallButton", "AcceptCurrentCallButton", "GroupCallRingJoinButton"],
        [VirtualKey.D] = ["DeclineIncomingCallButton", "DeclineCurrentCallButton", "GroupCallRingDeclineButton"],
        [VirtualKey.H] = ["HangUpCurrentCallButton", "ActiveCallBarHangUpButton", "LeaveGroupCallButton", "RemoteSessionEndButton"],
        [VirtualKey.M] = ["ToggleCurrentCallMuteButton", "ActiveCallBarMuteButton", "ToggleGroupMuteButton", "GroupCallStripMuteButton", "RemoteSessionSoundButton"],
        [VirtualKey.O] = ["ToggleCurrentCallCameraButton", "ToggleGroupCameraButton"],
        [VirtualKey.C] = ["StartCurrentChatCallButton", "StartGroupCallButton"],
    };

    // After a call is answered or started from the keyboard its screen opens a moment later (the core confirms it);
    // the focus goes to its microphone so the next keys work the call, not the chat behind it.
    private static readonly string[] CallScreenFocus = ["ToggleCurrentCallMuteButton", "ToggleGroupMuteButton"];

    private bool TryCallKey(VirtualKey key)
    {
        if (!CallKeys.TryGetValue(key, out string[]? names) || Content is not DependencyObject root
            || FindCallButton(root, names) is not ButtonBase button
            || FrameworkElementAutomationPeer.CreatePeerForElement(button) is not IInvokeProvider invoker)
        {
            return false;
        }

        invoker.Invoke();
        if (key is VirtualKey.A or VirtualKey.C)
        {
            FocusCallScreenSoon(tries: 15);
        }

        return true;
    }

    private void FocusCallScreenSoon(int tries)
    {
        Microsoft.UI.Dispatching.DispatcherQueueTimer timer = DispatcherQueue.CreateTimer();
        timer.Interval = TimeSpan.FromMilliseconds(200);
        timer.IsRepeating = false;
        timer.Tick += (_, _) =>
        {
            if (Content is DependencyObject root && FindCallButton(root, CallScreenFocus) is Control mute)
            {
                mute.Focus(FocusState.Keyboard);
            }
            else if (tries > 1)
            {
                FocusCallScreenSoon(tries - 1);
            }
        };
        timer.Start();
    }

    // The 1:1 call's screen covers the whole window: while it is up the focus is on it (nothing under it
    // is seen), and when it goes the focus comes back to the chat. A ringing call gets the fold button,
    // not Accept: Enter typed into the message box a moment before must not answer it.
    private void FollowCallScreenFocus(bool wasShown, bool shown, bool ringing)
    {
        if (wasShown == shown || screenControlViewer is not null)
        {
            return;
        }

        Control? focused = FocusedElement() as Control;
        bool onScreen = focused is not null && IsInside(focused, CallOverlayRoot);
        if (shown == onScreen)
        {
            return;
        }

        FocusState how = focused?.FocusState is FocusState.Keyboard ? FocusState.Keyboard : FocusState.Programmatic;
        DispatcherQueue.TryEnqueue(() =>
        {
            if (shown)
            {
                Control target = ringing || ToggleCurrentCallMuteButton.Visibility != Visibility.Visible
                    ? MinimizeCallButton
                    : ToggleCurrentCallMuteButton;
                target.Focus(how);
            }
            else if (ActiveCallBarReturnButton.Visibility == Visibility.Visible && ActiveCallBar.Visibility == Visibility.Visible)
            {
                ActiveCallBarReturnButton.Focus(how);
            }
            else
            {
                ChatComposerBorder.FocusInput(how);
            }
        });
    }

    private static ButtonBase? FindCallButton(DependencyObject root, string[] names)
    {
        List<ButtonBase> shown = FindAllVisible<ButtonBase>(root)
            .Where(button => button.IsEnabled && button.ActualWidth > 0 && names.Contains(button.Name))
            .ToList();
        return names.Select(name => shown.FirstOrDefault(button => button.Name == name)).FirstOrDefault(found => found is not null);
    }
}
