using System.Runtime.InteropServices;
using System.Text;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;

namespace Omni.Windows.App;

/// <summary>
/// The keyboard half of the UI test channel: keys pressed in this window and where the focus went.
/// The keys are posted to this window's own input window as the system would deliver them — never
/// injected into the system (SendInput would type into whatever window is in front, and someone may be
/// working at the machine). So the window does not have to be in front, and nothing leaves it.
/// </summary>
public sealed partial class MainWindow
{
    private const uint WmKeyDown = 0x0100;
    private const uint WmKeyUp = 0x0101;
    private const uint WmSysKeyDown = 0x0104;
    private const uint WmSysKeyUp = 0x0105;
    private const byte VkShift = 0x10, VkControl = 0x11, VkMenu = 0x12, VkLShift = 0xA0, VkLControl = 0xA2, VkLMenu = 0xA4;

    private delegate bool EnumWindowProc(nint hwnd, nint lParam);

    [DllImport("user32.dll")] private static extern nint GetFocus();
    [DllImport("user32.dll")] private static extern bool IsChild(nint parent, nint child);
    [DllImport("user32.dll")] private static extern bool PostMessageW(nint hwnd, uint msg, nint wParam, nint lParam);
    [DllImport("user32.dll")] private static extern bool GetKeyboardState(byte[] state);
    [DllImport("user32.dll")] private static extern bool SetKeyboardState(byte[] state);
    [DllImport("user32.dll")] private static extern uint MapVirtualKeyW(uint code, uint mapType);
    [DllImport("user32.dll")] private static extern bool EnumChildWindows(nint parent, EnumWindowProc callback, nint lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern int GetClassNameW(nint hwnd, StringBuilder name, int max);

    private static readonly Dictionary<string, (ushort Vk, bool Extended)> TestKeys = new(StringComparer.OrdinalIgnoreCase)
    {
        ["tab"] = (0x09, false), ["enter"] = (0x0D, false), ["esc"] = (0x1B, false), ["space"] = (0x20, false),
        ["pageup"] = (0x21, true), ["pagedown"] = (0x22, true), ["end"] = (0x23, true), ["home"] = (0x24, true),
        ["left"] = (0x25, true), ["up"] = (0x26, true), ["right"] = (0x27, true), ["down"] = (0x28, true),
        ["delete"] = (0x2E, true), ["backspace"] = (0x08, false), ["f2"] = (0x71, false), ["f6"] = (0x75, false), ["f10"] = (0x79, false),
        ["apps"] = (0x5D, true),
    };

    /// <summary>The window that takes this window's keys: the focused one if it is ours, else the input site.</summary>
    private nint KeyboardTargetWindow(out string how)
    {
        nint top = WinRT.Interop.WindowNative.GetWindowHandle(this);
        nint focus = GetFocus();
        if (focus != 0 && (focus == top || IsChild(top, focus)))
        {
            how = "focus";
            return focus;
        }

        nint found = 0;
        EnumChildWindows(top, (child, _) =>
        {
            StringBuilder name = new(128);
            GetClassNameW(child, name, name.Capacity);
            if (name.ToString().Contains("InputSite", StringComparison.OrdinalIgnoreCase))
            {
                found = child;
                return false;
            }

            return true;
        }, 0);
        how = found != 0 ? "input site" : "window";
        return found != 0 ? found : top;
    }

    // ui.key <key> [<key>…] — keys pressed in this window: tab, enter, esc, space, up/down/left/right,
    // home, end, pageup, pagedown, delete, backspace, f2, f6, apps, a letter or a digit; with shift+, ctrl+,
    // alt+ before it. Answers with where the focus is after the last one (as ui.focus).
    private async Task<string> PressTestKeysAsync(IReadOnlyList<string> args)
    {
        if (args.Count == 0)
        {
            return "error: ui.key <key> [<key>…], e.g. tab shift+tab down enter esc ctrl+f";
        }

        nint target = KeyboardTargetWindow(out string how);
        foreach (string chord in args)
        {
            string[] parts = chord.Split('+');
            string keyName = parts[^1];
            ushort vk;
            bool extended = false;
            if (TestKeys.TryGetValue(keyName, out var known))
            {
                (vk, extended) = known;
            }
            else if (keyName.Length == 1 && char.IsAsciiLetterOrDigit(keyName[0]))
            {
                vk = char.ToUpperInvariant(keyName[0]);
            }
            else
            {
                return "error: unknown key " + keyName;
            }

            bool shift = false, ctrl = false, alt = false;
            foreach (string modifier in parts[..^1])
            {
                switch (modifier.ToLowerInvariant())
                {
                    case "shift": shift = true; break;
                    case "ctrl": ctrl = true; break;
                    case "alt": alt = true; break;
                    default: return "error: unknown modifier " + modifier;
                }
            }

            // Modifiers are read from the thread's key state when the key is handled, not from the message.
            byte[] saved = new byte[256];
            GetKeyboardState(saved);
            byte[] held = (byte[])saved.Clone();
            void Hold(bool on, byte vkGeneric, byte vkLeft)
            {
                if (on)
                {
                    held[vkGeneric] |= 0x80;
                    held[vkLeft] |= 0x80;
                }
            }

            Hold(shift, VkShift, VkLShift);
            Hold(ctrl, VkControl, VkLControl);
            Hold(alt, VkMenu, VkLMenu);
            SetKeyboardState(held);
            nint scan = (nint)MapVirtualKeyW(vk, 0);
            nint down = 1 | (scan << 16) | (extended ? 1 << 24 : 0) | (alt ? 1 << 29 : 0);
            nint up = down | (1 << 30) | unchecked((nint)0x80000000u);
            PostMessageW(target, alt ? WmSysKeyDown : WmKeyDown, vk, down);
            PostMessageW(target, alt ? WmSysKeyUp : WmKeyUp, vk, up);
            // Let the window handle the key with the modifiers held, then give the state back.
            await Task.Delay(120);
            SetKeyboardState(saved);
        }

        await Task.Delay(80);
        return $"ok ({how}) " + DescribeTestFocus();
    }

    // ui.focus — what has the keyboard focus: its kind, name, how it got the focus (a visible focus
    // rectangle needs Keyboard), where it is in the window and whether it can be seen.
    private string DescribeTestFocus()
    {
        if (Content is not UIElement { XamlRoot: { } root })
        {
            return "focus=none (no content)";
        }

        if (FocusManager.GetFocusedElement(root) is not DependencyObject focused)
        {
            return "focus=none";
        }

        StringBuilder text = new();
        text.Append("focus=").Append(DescribeTestElement(focused));
        if (focused is UIElement element)
        {
            if (focused is Microsoft.UI.Xaml.Controls.Control control)
            {
                text.Append(" state=").Append(control.FocusState);
            }

            try
            {
                var box = element.TransformToVisual(null).TransformBounds(new global::Windows.Foundation.Rect(0, 0, element.ActualSize.X, element.ActualSize.Y));
                text.Append($" at={box.X:F0},{box.Y:F0} size={box.Width:F0}x{box.Height:F0}");
                bool inside = box.Right > 0 && box.Bottom > 0 && box.Left < root.Size.Width && box.Top < root.Size.Height;
                text.Append(" on_screen=").Append(inside && box.Width > 0 && box.Height > 0 ? "yes" : "no");
            }
            catch (ArgumentException)
            {
                text.Append(" at=? (not in the tree)");
            }
        }

        // The nearest named parents say where in the window the focus is.
        List<string> path = [];
        for (DependencyObject? up = VisualTreeHelper.GetParent(focused); up is not null && path.Count < 4; up = VisualTreeHelper.GetParent(up))
        {
            if (up is FrameworkElement { Name.Length: > 0 } named)
            {
                path.Add(named.Name);
            }
        }

        text.Append(" in=").Append(path.Count == 0 ? "-" : string.Join('<', path));
        return text.ToString();
    }

    private static string DescribeTestElement(DependencyObject node)
    {
        string kind = node.GetType().Name;
        string name = node is FrameworkElement { Name.Length: > 0 } element ? "#" + element.Name : string.Empty;
        string label = node is UIElement ui ? Microsoft.UI.Xaml.Automation.AutomationProperties.GetName(ui) : string.Empty;
        if (label.Length == 0 && node is Microsoft.UI.Xaml.Controls.ContentControl { Content: { } content })
        {
            label = ShownText(content);
        }

        if (label.Length == 0 && node is Microsoft.UI.Xaml.Controls.TextBox box)
        {
            label = box.PlaceholderText ?? string.Empty;
        }

        return label.Length > 0 ? $"{kind}{name}«{label}»" : kind + name;
    }
}
