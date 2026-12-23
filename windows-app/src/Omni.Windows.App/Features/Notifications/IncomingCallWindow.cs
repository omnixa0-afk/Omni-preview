using System;
using Microsoft.UI;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;
using Windows.Graphics;

namespace Omni.Windows.App.Features.Notifications;

/// <summary>
/// A call ringing at us while Omni's window is not in front (hidden, minimised, under other windows):
/// a small window over all others in the bottom-right corner, as Telegram's — who calls and two buttons
/// (docs/decisions/notifications.md «Звонки»). It does not take the focus, so what one types elsewhere
/// is not cut. One window, reused: the shell shows it while a call rings and hides it as soon as the
/// call stops ringing or the main window comes to the front.
/// </summary>
internal sealed class IncomingCallWindow
{
    private const int WidthDip = 360;
    private const int HeightDip = 132;
    private const int MarginDip = 16;

    private readonly Window window;
    private readonly TextBlock titleText;
    private readonly TextBlock subtitleText;
    private readonly AvatarView avatar;
    private readonly Button acceptButton;
    private readonly Button declineButton;
    private readonly Grid root;
    private string? shownKey;

    /// <summary>«Принять» / «Присоединиться» was pressed.</summary>
    internal event Action? Accepted;

    /// <summary>«Отклонить» was pressed.</summary>
    internal event Action? Declined;

    /// <summary>The window's body was pressed: open Omni on the call.</summary>
    internal event Action? Opened;

    internal IncomingCallWindow()
    {
        titleText = new TextBlock { FontSize = 15, FontWeight = Microsoft.UI.Text.FontWeights.SemiBold, TextTrimming = TextTrimming.CharacterEllipsis, MaxLines = 1 };
        subtitleText = new TextBlock { FontSize = 12.5, Opacity = 0.72, TextTrimming = TextTrimming.CharacterEllipsis, MaxLines = 1 };
        avatar = new AvatarView { Size = 44, VerticalAlignment = VerticalAlignment.Center };
        acceptButton = new Button { HorizontalAlignment = HorizontalAlignment.Stretch, Style = (Style)Application.Current.Resources["AccentPrimaryButtonStyle"] };
        declineButton = new Button { HorizontalAlignment = HorizontalAlignment.Stretch, Content = Loc.T("Отклонить"), Style = (Style)Application.Current.Resources["DangerButtonStyle"] };
        // The styles' minimum widths (176 and 108) are for a page; here two halves of a narrow window
        // («Присоединиться» was cut off, live 2026-12-13).
        acceptButton.MinWidth = 0;
        declineButton.MinWidth = 0;
        acceptButton.Padding = new Thickness(10, 8, 10, 8);
        declineButton.Padding = new Thickness(10, 8, 10, 8);
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetAutomationId(acceptButton, "IncomingCallWindowAccept");
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetAutomationId(declineButton, "IncomingCallWindowDecline");
        acceptButton.Click += (_, _) => Accepted?.Invoke();
        declineButton.Click += (_, _) => Declined?.Invoke();

        StackPanel texts = new() { VerticalAlignment = VerticalAlignment.Center, Spacing = 2 };
        texts.Children.Add(titleText);
        texts.Children.Add(subtitleText);
        Grid head = new() { ColumnSpacing = 12 };
        head.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        head.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        head.Children.Add(avatar);
        Grid.SetColumn(texts, 1);
        head.Children.Add(texts);
        head.Tapped += (_, _) => Opened?.Invoke();

        Grid buttons = new() { ColumnSpacing = 8 };
        buttons.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        buttons.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        buttons.Children.Add(declineButton);
        Grid.SetColumn(acceptButton, 1);
        buttons.Children.Add(acceptButton);

        root = new Grid
        {
            Padding = new Thickness(14, 12, 14, 12),
            RowSpacing = 12,
            Background = (Brush)Application.Current.Resources["OmniBgPanelBrush"],
        };
        root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        root.RowDefinitions.Add(new RowDefinition { Height = GridLength.Auto });
        root.Children.Add(head);
        Grid.SetRow(buttons, 1);
        root.Children.Add(buttons);

        window = new Window { Content = root, Title = Loc.T("Omni — входящий звонок") };
        window.AppWindow.IsShownInSwitchers = false;
        if (window.AppWindow.Presenter is OverlappedPresenter presenter)
        {
            presenter.IsAlwaysOnTop = true;
            presenter.IsResizable = false;
            presenter.IsMaximizable = false;
            presenter.IsMinimizable = false;
            presenter.SetBorderAndTitleBar(hasBorder: true, hasTitleBar: false);
        }
    }

    internal bool IsShown => shownKey is not null;

    /// <summary>The call it shows now (its call id, or the group's for a group call), or null.</summary>
    internal string? ShownKey => shownKey;

    /// <summary>Show (or update) the window for a call; <paramref name="key"/> tells calls apart.</summary>
    internal void Show(string key, string title, string subtitle, string acceptText, string avatarText, ImageSource? picture, Brush? fill)
    {
        root.RequestedTheme = MainWindowPresentation.ActiveTheme;
        titleText.Text = title;
        subtitleText.Text = subtitle;
        acceptButton.Content = acceptText;
        avatar.Text = avatarText;
        avatar.Picture = picture;
        avatar.Fill = fill;
        if (shownKey == key)
        {
            return;
        }

        shownKey = key;
        PlaceInCorner();
        window.AppWindow.Show(activateWindow: false);
    }

    internal void Hide()
    {
        if (shownKey is null)
        {
            return;
        }
        shownKey = null;
        window.AppWindow.Hide();
    }

    internal void Close()
    {
        shownKey = null;
        window.Close();
    }

    /// <summary>The test channel presses the buttons the way a click does.</summary>
    internal void Press(bool accept)
    {
        if (accept)
        {
            Accepted?.Invoke();
        }
        else
        {
            Declined?.Invoke();
        }
    }

    internal string Describe()
        => shownKey is null ? "hidden" : $"shown\tkey={shownKey}\ttitle={titleText.Text}\tsubtitle={subtitleText.Text}\taccept={acceptButton.Content}";

    // Bottom-right of the work area (above the taskbar) of the primary screen, where Windows puts its own
    // notifications.
    private void PlaceInCorner()
    {
        DisplayArea area = DisplayArea.Primary;
        double scale = (window.Content?.XamlRoot?.RasterizationScale) ?? GetScaleForArea(area);
        int width = (int)Math.Round(WidthDip * scale);
        int height = (int)Math.Round(HeightDip * scale);
        int margin = (int)Math.Round(MarginDip * scale);
        RectInt32 work = area.WorkArea;
        window.AppWindow.MoveAndResize(new RectInt32(
            work.X + work.Width - width - margin,
            work.Y + work.Height - height - margin,
            width,
            height));
    }

    private static double GetScaleForArea(DisplayArea area)
    {
        // Before the window was ever shown there is no XamlRoot: ask the monitor for its scale.
        nint monitor = Win32Interop.GetMonitorFromDisplayId(area.DisplayId);
        return GetDpiForMonitor(monitor, 0, out uint dpiX, out _) == 0 ? dpiX / 96.0 : 1.0;
    }

    [System.Runtime.InteropServices.DllImport("shcore.dll")]
    private static extern int GetDpiForMonitor(nint monitor, int type, out uint dpiX, out uint dpiY);
}
