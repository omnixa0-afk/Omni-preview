using System;
using System.Collections.Generic;
using System.Linq;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// A settings row with a slider over named stops: the title on the left, the chosen value on the right,
/// the track under both. The value follows the thumb; it is taken when the thumb is let go, or a moment
/// after the last key, so passing over «3 дня» on the way asks nothing.
/// </summary>
internal static class StopSlider
{
    private static readonly TimeSpan AfterLastKey = TimeSpan.FromMilliseconds(900);

    /// <param name="stops">Smallest first; 0 stands for «no limit» and goes last.</param>
    /// <param name="now">The value in force; one that is not a stop gets a stop of its own.</param>
    /// <param name="taken">Called with a value other than the one in force.</param>
    internal static SettingRow Row(
        string header, string description, IEnumerable<long> stops, long now, Func<long, string> words, Action<long> taken)
    {
        long[] values = Stops(stops, now);
        TextBlock value = new()
        {
            Text = words(now),
            Foreground = (Brush)Application.Current.Resources["OmniAccentBrush"],
        };
        Slider slider = new()
        {
            Minimum = 0,
            Maximum = values.Length - 1,
            StepFrequency = 1,
            Value = Array.IndexOf(values, now),
            IsThumbToolTipEnabled = false,
            Margin = new Thickness(0, 2, 0, -6),
        };
        AutomationProperties.SetName(slider, header);
        AutomationProperties.SetHelpText(slider, value.Text);

        bool held = false;
        bool told = false;
        DispatcherTimer settle = new() { Interval = AfterLastKey };
        void Take()
        {
            settle.Stop();
            long chosen = values[(int)slider.Value];
            if (!told && chosen != now)
            {
                told = true; // the page is built again after it
                taken(chosen);
            }
        }

        settle.Tick += (_, _) => Take();
        slider.ValueChanged += (_, _) =>
        {
            value.Text = words(values[(int)slider.Value]);
            AutomationProperties.SetHelpText(slider, value.Text);
            settle.Stop();
            if (!held)
            {
                settle.Start();
            }
        };
        // The slider handles the pointer itself: heard all the same.
        slider.AddHandler(UIElement.PointerPressedEvent, new PointerEventHandler((_, _) => held = true), handledEventsToo: true);
        slider.AddHandler(UIElement.PointerCaptureLostEvent, new PointerEventHandler((_, _) =>
        {
            held = false;
            Take();
        }), handledEventsToo: true);
        slider.Unloaded += (_, _) => settle.Stop();
        return new SettingRow { Header = header, Description = description, Control = value, Details = slider };
    }

    /// <summary>The stops in order with <paramref name="now"/> among them; 0, «no limit», is the last.</summary>
    internal static long[] Stops(IEnumerable<long> stops, long now)
        => stops.Append(now).Append(0).Distinct().OrderBy(stop => stop == 0 ? long.MaxValue : stop).ToArray();
}
