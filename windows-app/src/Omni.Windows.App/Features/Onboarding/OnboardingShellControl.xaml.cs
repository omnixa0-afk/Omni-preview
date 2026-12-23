using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Windows.System;

namespace Omni.Windows.App.Features.Onboarding;

public sealed partial class OnboardingShellControl : UserControl
{
    public OnboardingShellControl()
    {
        InitializeComponent();
        // The status box speaks only when there is something to say.
        OnboardingStatusTextBlock.RegisterPropertyChangedCallback(TextBlock.TextProperty, (_, _) =>
            OnboardingStatusBorder.Visibility = string.IsNullOrWhiteSpace(OnboardingStatusTextBlock.Text)
                ? Visibility.Collapsed
                : Visibility.Visible);
        // Enter in a one-line field goes on to the next one, and from the last to the step's button.
        OnboardingFormCard.AddHandler(KeyDownEvent, new KeyEventHandler(OnFormKeyDown), handledEventsToo: false);
    }

    private Panel? stepToFocus;

    /// The step on screen: its first field or button takes the focus, so the keys work from the start
    /// (shown with its frame only when the keyboard was used last). A window not yet in front takes no
    /// focus: then it is given when the window comes to the front (RetryStepFocus).
    internal void FocusStep(Panel step)
    {
        stepToFocus = step;
        DispatcherQueue.TryEnqueue(RetryStepFocus);
    }

    internal void RetryStepFocus()
    {
        // Something of the step already has it (a person clicked a field): left there. The page's own
        // scroller takes the focus as the window comes to the front — that is nothing yet.
        if (stepToFocus is not { Visibility: Visibility.Visible } step || XamlRoot is not { } root
            || FocusManager.GetFocusedElement(root) is Control and not ScrollViewer and not OnboardingShellControl)
        {
            return;
        }

        if (FocusManager.FindFirstFocusableElement(step) is Control first && first.Focus(FocusState.Programmatic))
        {
            stepToFocus = null;
        }
    }

    private void OnFormKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key == VirtualKey.Enter
            && e.OriginalSource is TextBox { AcceptsReturn: false } or PasswordBox)
        {
            // Found by hand: the framework's own Next takes no search root (it throws).
            List<Control> stops = [];
            CollectStops(OnboardingFormCard, stops);
            int at = stops.IndexOf((Control)e.OriginalSource);
            if (at >= 0 && at + 1 < stops.Count)
            {
                e.Handled = stops[at + 1].Focus(FocusState.Keyboard);
            }
        }
    }

    private static void CollectStops(DependencyObject node, List<Control> stops)
    {
        if (node is UIElement { Visibility: Visibility.Collapsed })
        {
            return;
        }

        if (node is Control { IsTabStop: true, IsEnabled: true } control && control.ActualWidth > 0)
        {
            stops.Add(control);
        }

        int count = Microsoft.UI.Xaml.Media.VisualTreeHelper.GetChildrenCount(node);
        for (int index = 0; index < count; index++)
        {
            CollectStops(Microsoft.UI.Xaml.Media.VisualTreeHelper.GetChild(node, index), stops);
        }
    }
}
