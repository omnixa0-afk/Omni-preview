using System;
using System.Runtime.InteropServices;
using Microsoft.UI;
using Microsoft.UI.Text;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Microsoft.UI.Xaml.Shapes;
using Windows.Graphics;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// The owner's bar for the whole of a remote-control session (docs/decisions/remote-access-for-contacts.md):
/// "Имя управляет этим компьютером · [Остановить]", above every window at the top of the primary display.
/// It cannot be closed or hidden while the session runs — only "Остановить" (or the session ending) takes
/// it away. Visible to the controller too, on purpose: nothing about the session is hidden from either side.
/// It opens saying what the other side sees and hears, folds to one line after a few seconds and
/// opens again under the pointer; it is dragged along the top edge by any place but the button. It stands
/// beside the centre: the centre is where the controller's own handle lies over this picture.
/// UI thread only.
/// </summary>
internal sealed class RemoteControlBar
{
    private const double LongestTextDip = 340;
    private const int TopMarginDip = 6;
    /// From the centre of the display to the bar's left edge, of the display's width.
    private const double BesideCentre = 0.08;
    private static readonly TimeSpan FoldAfter = TimeSpan.FromSeconds(6);

    /// Where the owner dragged it, kept for the next session of this run.
    private static int? draggedToX;

    private readonly DispatcherTimer foldTimer = new() { Interval = FoldAfter };
    private Window? window;
    private Grid? content;
    private TextBlock? message;
    private TextBlock? details;
    private string? callId;
    private bool allowClose;
    private (int PointerX, int WindowX)? drag;

    /// "Остановить" was pressed for this call id.
    public event Action<string>? StopRequested;

    public RemoteControlBar() => foldTimer.Tick += (_, _) => Fold();

    public void Show(string text, string whatIsShared, string sessionCallId)
    {
        bool newSession = callId != sessionCallId;
        callId = sessionCallId;
        if (window is null)
        {
            Create();
        }

        // Called on every refresh of the call: lay out again only for something new.
        if (message!.Text != text || details!.Text != whatIsShared)
        {
            message.Text = text;
            details!.Text = whatIsShared;
            ToolTipService.SetToolTip(message, text);
            Fit();
        }

        if (!window!.AppWindow.IsVisible)
        {
            Unfold();
            window.AppWindow.Show(false); // never steal focus from what the owner is doing
            foldTimer.Start();
        }
        else if (newSession)
        {
            Unfold();
            foldTimer.Start();
        }
    }

    public bool IsVisible => window?.AppWindow.IsVisible == true;

    public void Hide()
    {
        foldTimer.Stop();
        if (window?.AppWindow.IsVisible == true)
        {
            window.AppWindow.Hide();
        }
    }

    public void Close()
    {
        allowClose = true;
        foldTimer.Stop();
        window?.Close();
        window = null;
    }

    private void Create()
    {
        SolidColorBrush white = new(Colors.White);
        SolidColorBrush red = new(ColorHelper.FromArgb(0xFF, 0xD1, 0x34, 0x38));
        message = new TextBlock
        {
            FontSize = 13,
            FontWeight = FontWeights.SemiBold,
            Foreground = white,
            MaxWidth = LongestTextDip,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        details = new TextBlock
        {
            FontSize = 12,
            Foreground = white,
            Opacity = 0.75,
            MaxWidth = LongestTextDip,
            TextTrimming = TextTrimming.CharacterEllipsis,
        };
        StackPanel texts = new() { VerticalAlignment = VerticalAlignment.Center, Children = { message, details } };

        Button stop = new()
        {
            Content = Loc.T("Остановить"),
            VerticalAlignment = VerticalAlignment.Center,
            FontSize = 13,
            MinHeight = 0,
            Padding = new Thickness(12, 3, 12, 4),
            Background = red,
            Foreground = white,
            BorderThickness = new Thickness(0),
            CornerRadius = new CornerRadius(6),
        };
        // Its own colours under the pointer too: the theme's would turn it grey.
        stop.Resources["ButtonBackgroundPointerOver"] = new SolidColorBrush(ColorHelper.FromArgb(0xFF, 0xE0, 0x4A, 0x4E));
        stop.Resources["ButtonBackgroundPressed"] = new SolidColorBrush(ColorHelper.FromArgb(0xFF, 0xB0, 0x2A, 0x2E));
        stop.Resources["ButtonForegroundPointerOver"] = white;
        stop.Resources["ButtonForegroundPressed"] = white;
        stop.Click += (_, _) =>
        {
            if (callId is { } id)
            {
                StopRequested?.Invoke(id);
            }
        };

        // The sign that is seen from the corner of the eye: a red light, like a recording one.
        Ellipse light = new() { Width = 10, Height = 10, Fill = red, VerticalAlignment = VerticalAlignment.Center };

        content = new Grid { Padding = new Thickness(14, 5, 6, 5), ColumnSpacing = 12 };
        for (int column = 0; column < 3; column++)
        {
            content.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        }

        Grid.SetColumn(texts, 1);
        Grid.SetColumn(stop, 2);
        content.Children.Add(light);
        content.Children.Add(texts);
        content.Children.Add(stop);

        Grid root = new()
        {
            // The same surface as the controller's session handle.
            Background = new SolidColorBrush(ColorHelper.FromArgb(0xFF, 0x1F, 0x1F, 0x24)),
            RequestedTheme = ElementTheme.Dark,
            Children = { content },
        };
        AutomationProperties.SetName(root, Loc.T("Omni — удалённое управление"));
        root.Loaded += (_, _) => Fit();
        root.PointerEntered += (_, _) =>
        {
            foldTimer.Stop();
            Unfold();
        };
        root.PointerExited += (_, _) => foldTimer.Start();
        root.PointerPressed += OnPressed;
        root.PointerMoved += OnMoved;
        root.PointerReleased += (_, e) =>
        {
            drag = null;
            root.ReleasePointerCapture(e.Pointer);
        };
        root.PointerCaptureLost += (_, _) => drag = null;

        window = new Window { Content = root, Title = Loc.T("Omni — удалённое управление") };
        AppWindow appWindow = window.AppWindow;
        if (appWindow.Presenter is OverlappedPresenter presenter)
        {
            presenter.IsAlwaysOnTop = true;
            presenter.IsResizable = false;
            presenter.IsMaximizable = false;
            presenter.IsMinimizable = false;
            presenter.SetBorderAndTitleBar(true, false);
        }

        appWindow.IsShownInSwitchers = false;
        appWindow.Closing += (_, args) =>
        {
            if (!allowClose)
            {
                args.Cancel = true; // Alt+F4 does not hide the fact that someone controls this computer
            }
        };
    }

    private void Unfold() => SetDetailsShown(Visibility.Visible);

    private void Fold()
    {
        foldTimer.Stop();
        SetDetailsShown(Visibility.Collapsed);
    }

    private void SetDetailsShown(Visibility visibility)
    {
        if (details is not null && details.Visibility != visibility)
        {
            details.Visibility = visibility;
            Fit();
        }
    }

    /// The window is as large as what it says; its left edge stays where it is.
    private void Fit()
    {
        if (window is null || content is null)
        {
            return;
        }

        content.Measure(new global::Windows.Foundation.Size(double.PositiveInfinity, double.PositiveInfinity));
        double scale = GetDpiForWindow(Win32Interop.GetWindowFromWindowId(window.AppWindow.Id)) / 96.0;
        if (scale <= 0)
        {
            scale = 1;
        }

        // Not ResizeClient: it leaves room for the title bar this window does not have.
        SizeInt32 whole = window.AppWindow.Size;
        SizeInt32 client = window.AppWindow.ClientSize;
        window.AppWindow.Resize(new SizeInt32(
            (int)Math.Ceiling(content.DesiredSize.Width * scale) + whole.Width - client.Width,
            (int)Math.Ceiling(content.DesiredSize.Height * scale) + whole.Height - client.Height));
        RectInt32 work = DisplayArea.Primary.WorkArea;
        MoveTo(draggedToX ?? work.X + (int)(work.Width * (0.5 + BesideCentre)), scale);
    }

    private void MoveTo(int x, double scale)
    {
        RectInt32 work = DisplayArea.Primary.WorkArea;
        int last = work.X + Math.Max(0, work.Width - window!.AppWindow.Size.Width);
        window.AppWindow.Move(new PointInt32(Math.Clamp(x, work.X, last), work.Y + (int)(TopMarginDip * scale)));
    }

    private void OnPressed(object sender, PointerRoutedEventArgs e)
    {
        if (window is not null && GetCursorPos(out PointInt32 pointer))
        {
            drag = (pointer.X, window.AppWindow.Position.X);
            ((UIElement)sender).CapturePointer(e.Pointer);
        }
    }

    private void OnMoved(object sender, PointerRoutedEventArgs e)
    {
        if (window is null || drag is not { } start || !GetCursorPos(out PointInt32 pointer) || pointer.X == start.PointerX)
        {
            return;
        }

        MoveTo(start.WindowX + pointer.X - start.PointerX,
            GetDpiForWindow(Win32Interop.GetWindowFromWindowId(window.AppWindow.Id)) / 96.0);
        draggedToX = window.AppWindow.Position.X;
    }

    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr hwnd);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetCursorPos(out PointInt32 point);
}
