using System;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;

namespace Omni.Windows.App.Features.Calls;

/// <summary>What the call's buttons for a screen share's sound show.</summary>
/// <param name="Sharing">We share: the switch is shown.</param>
/// <param name="On">Our share goes with sound.</param>
/// <param name="Unavailable">It should, but this computer gives none.</param>
/// <param name="Arrives">Someone's share comes in with sound: its volume is shown.</param>
/// <param name="Volume">0 to 1.</param>
internal readonly record struct ShareSoundView(bool Sharing, bool On, bool Unavailable, bool Arrives, double Volume);

public sealed partial class ShareSoundButtons : UserControl
{
    private bool rendering;

    public ShareSoundButtons()
    {
        InitializeComponent();
        ShareSoundButton.Click += (_, _) => SoundToggled?.Invoke();
        ShareVolumeSlider.ValueChanged += (_, e) =>
        {
            if (!rendering)
            {
                VolumeChanged?.Invoke(e.NewValue / 100);
            }
        };
        ShareVolumeButton.PointerWheelChanged += OnWheel;
        ShareVolumeSlider.PointerWheelChanged += OnWheel;
    }

    internal event Action? SoundToggled;

    internal event Action<double>? VolumeChanged;

    internal void Render(ShareSoundView view)
    {
        ShareSoundButton.Visibility = view.Sharing ? Visibility.Visible : Visibility.Collapsed;
        ShareVolumeButton.Visibility = view.Arrives ? Visibility.Visible : Visibility.Collapsed;
        Visibility = view.Sharing || view.Arrives ? Visibility.Visible : Visibility.Collapsed;

        bool heard = view.On && !view.Unavailable;
        ShareSoundButton.IsOn = heard;
        ShareSoundIcon.Glyph = heard ? "\uE767" : "\uE74F";
        AutomationProperties.SetName(
            ShareSoundButton,
            heard ? Loc.T("Показывать без звука") : Loc.T("Показывать со звуком"));
        ToolTipService.SetToolTip(
            ShareSoundButton,
            view.Unavailable ? Loc.T("Звук этого компьютера передать не удалось. Нажмите, чтобы попробовать ещё раз.")
            : heard ? Loc.T("Собеседники слышат звук этого компьютера")
            : Loc.T("Собеседники не слышат звук этого компьютера"));

        int percent = (int)Math.Round(view.Volume * 100);
        rendering = true;
        ShareVolumeSlider.Value = percent;
        rendering = false;
        ShareVolumeText.Text = $"{percent} %";
        ShareVolumeIcon.Glyph = percent == 0 ? "\uE74F" : percent < 34 ? "\uE993" : percent < 67 ? "\uE994" : "\uE995";
    }

    private void OnWheel(object sender, PointerRoutedEventArgs e)
    {
        ShareVolumeSlider.Value += e.GetCurrentPoint(this).Properties.MouseWheelDelta / 120.0 * 5;
        e.Handled = true;
    }
}
