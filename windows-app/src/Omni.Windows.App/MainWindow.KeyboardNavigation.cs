using Microsoft.UI.Input;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;
using Omni.Windows.App.ViewModels;
using Windows.System;
using Windows.UI.Core;

namespace Omni.Windows.App;

/// <summary>
/// The whole window from the keyboard (owner, 2026-12-14: «весь цикл использования приложения — чисто
/// с клавы»). The window is columns: the sections' rail, then the open section's own columns (its list,
/// its content), found the same way in every section — the columns of the grid that holds the section's
/// RailSplitter. Left and Right go to the neighbouring column, Up and Down move inside one; F6 and
/// Shift+F6 do the same round the window. Enter in a list goes into what it opened, Esc from the
/// content goes back to the list. A column is entered where it was left.
///
/// Keys a control needs itself stay its own: arrows in a text box move the caret, in a list they move
/// along it, in a drop-down or a slider they change it; menus, dialogs and flyouts are not columns and
/// keep their keys. While we control a shared screen every key goes to the sharer, none of it here.
/// </summary>
public sealed partial class MainWindow
{
    private readonly Dictionary<UIElement, WeakReference<UIElement>> keyboardColumnLastFocus = new();

    private static readonly HashSet<string> SidePanelNames = ["ChatContactInfoPanel", "GroupInfoPanel"];

    private void WireKeyboardNavigation()
    {
        if (Content is not UIElement root)
        {
            return;
        }

        // A list takes Enter for itself (it selects) and marks it handled: the row's Enter is still ours.
        root.AddHandler(UIElement.PreviewKeyDownEvent, new KeyEventHandler(OnKeyboardNavigationPreviewKeyDown), handledEventsToo: true);
        root.AddHandler(UIElement.KeyDownEvent, new KeyEventHandler(OnKeyboardNavigationKeyDown), handledEventsToo: true);
        // Tab enters the rail once, at the open section; the arrows walk it.
        AuthenticatedNavigationView.TabFocusNavigation = KeyboardNavigationMode.Once;
        AuthenticatedNavigationView.GettingFocus += OnRailGettingFocus;
        FocusManager.GettingFocus += OnAnyGettingFocus;
    }

    // Keyboard focus is one line in the accent along the control's own rounded shape, not the system's
    // white-and-black double frame (owner, 2026-12-15: «топорно»). The system styles take their focus
    // colours from the framework's own resources, not the app's, so they are set on the control itself
    // as it takes the focus.
    private void OnAnyGettingFocus(object? sender, GettingFocusEventArgs args)
    {
        if (args.NewFocusedElement is not FrameworkElement element || element.XamlRoot != (Content as UIElement)?.XamlRoot)
        {
            return;
        }

        Microsoft.UI.Xaml.Media.Brush clear = new SolidColorBrush(Microsoft.UI.Colors.Transparent);
        string theme = element.ActualTheme == ElementTheme.Light ? "Light" : "Dark";
        if (Application.Current.Resources.ThemeDictionaries.TryGetValue(theme, out object? dictionary)
            && dictionary is ResourceDictionary themed && themed.TryGetValue("OmniAccentBrush", out object? accent)
            && accent is Microsoft.UI.Xaml.Media.Brush accentBrush)
        {
            element.FocusVisualPrimaryBrush = accentBrush;
        }

        element.FocusVisualSecondaryBrush = clear;
        element.FocusVisualPrimaryThickness = new Thickness(2);
        element.FocusVisualSecondaryThickness = new Thickness(0);
    }

    // A window that was not in front took no focus: given when it comes to the front, after the
    // activation's own focus (onto the page's scroller) settles.
    private void GiveFocusOnActivation(bool becameActive)
    {
        if (!becameActive)
        {
            return;
        }

        if (windowState.Onboarding.ShellMode == AppShellMode.Onboarding)
        {
            DispatcherQueue.TryEnqueue(OnboardingSectionHost.RetryStepFocus);
        }
        else if (windowState.Onboarding.ShellMode == AppShellMode.Authenticated)
        {
            DispatcherQueue.TryEnqueue(FocusOpenSectionIfNothing);
        }
    }

    private void FocusOpenSectionIfNothing()
    {
        if (FocusedElement() is Control and not ScrollViewer)
        {
            return;
        }

        if (AuthenticatedNavigationView.SelectedItem is Control current)
        {
            current.Focus(FocusState.Programmatic);
        }
    }

    private void OnRailGettingFocus(UIElement sender, GettingFocusEventArgs args)
    {
        if (args.FocusState != FocusState.Keyboard
            || args.Direction is not (FocusNavigationDirection.Next or FocusNavigationDirection.Previous)
            || args.OldFocusedElement is DependencyObject old && IsInside(old, AuthenticatedNavigationView)
            || AuthenticatedNavigationView.SelectedItem is not { } current
            || ReferenceEquals(args.NewFocusedElement, current))
        {
            return;
        }

        args.TrySetNewFocusedElement(current);
    }

    // Arrows first, before the focused control: a button or a list row would otherwise not hear them.
    private void OnKeyboardNavigationPreviewKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Handled)
        {
            return;
        }

        if (screenControlViewer is null && IsKeyDown(VirtualKey.Control) && IsKeyDown(VirtualKey.Shift)
            && !IsKeyDown(VirtualKey.Menu) && TryCallKey(e.Key))
        {
            e.Handled = true;
            return;
        }

        if (e.Key is not (VirtualKey.Left or VirtualKey.Right or VirtualKey.Up or VirtualKey.Down)
            || screenControlViewer is not null || AnyModifierDown()
            || FocusedElement() is not DependencyObject focused || KeepsArrow(focused, e.Key))
        {
            return;
        }

        List<List<UIElement>> columns = KeyboardColumns();
        int column = ColumnOf(focused, columns);
        if (column < 0)
        {
            return; // a menu, a dialog, a flyout: not a column
        }

        if (e.Key is VirtualKey.Left or VirtualKey.Right)
        {
            // Along a row of buttons inside the column first (a call's control bar, a box and its
            // buttons); the next column only past the row's end. A list's row has nothing beside it.
            if (focused is not SelectorItem
                && columns[column].FirstOrDefault(part => IsInside(focused, part)) is UIElement within)
            {
                FocusNavigationDirection side = e.Key == VirtualKey.Right ? FocusNavigationDirection.Right : FocusNavigationDirection.Left;
                FindNextElementOptions inColumn = new() { SearchRoot = within };
                if (FocusManager.FindNextElement(side, inColumn) is UIElement beside
                    && !ReferenceEquals(beside, focused) && IsInside(beside, within)
                    && focused is UIElement here && OnOneRow(here, beside, e.Key == VirtualKey.Right)
                    && FocusManager.TryMoveFocus(side, inColumn))
                {
                    e.Handled = true;
                    return;
                }
            }

            int to = column + (e.Key == VirtualKey.Right ? 1 : -1);
            if (to < 0 || to >= columns.Count)
            {
                // Past the last column the key does nothing — a switch would flip by it unseen.
                e.Handled = focused is ToggleSwitch;
                return;
            }

            // Moved once the key is through: a list row that has the key refuses to give the focus away
            // while it is handling it.
            e.Handled = true;
            // Right on a list's row opens it first, as Enter does, then goes into what it opened.
            bool opens = false;
            if (e.Key == VirtualKey.Right && focused is SelectorItem row
                && ItemsControl.ItemsControlFromItemContainer(row) is ListViewBase { SelectionMode: not ListViewSelectionMode.None } rowList)
            {
                rowList.SelectedItem = rowList.ItemFromContainer(row);
                opens = true;
            }

            DispatcherQueue.TryEnqueue(() => MoveToColumn(KeyboardColumns(), column, to, focused, preferEntry: opens));
            return;
        }

        // A list moves along its rows by itself; past its first or last row the arrow leaves it (from
        // the last message down to the message box).
        if (focused is SelectorItem selectorRow)
        {
            if (ItemsControl.ItemsControlFromItemContainer(selectorRow) is not ListViewBase rows)
            {
                return;
            }

            int index = rows.IndexFromContainer(selectorRow);
            bool atEdge = e.Key == VirtualKey.Up ? index == 0 : index == rows.Items.Count - 1;
            if (!atEdge)
            {
                return;
            }
        }

        UIElement? searchRoot = columns[column].FirstOrDefault(part => IsInside(focused, part));
        if (searchRoot is null)
        {
            return;
        }

        FindNextElementOptions options = new() { SearchRoot = searchRoot };
        e.Handled = FocusManager.TryMoveFocus(
            e.Key == VirtualKey.Down ? FocusNavigationDirection.Down : FocusNavigationDirection.Up, options);
        // On the rail the arrows switch the section, as tabs do (owner, 2026-12-15: «думал что
        // стрелочками будет переключаться»); a switch costs a frame or two.
        if (e.Handled && column == 0 && FocusedElement() is Features.Shared.ShellRailItem item)
        {
            AuthenticatedNavigationView.SelectedItem = item;
        }
    }

    // The rest after the focused control: it handles Enter and Esc of its own first (a dialog closes, a
    // recording is cancelled, a message is sent).
    private void OnKeyboardNavigationKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (screenControlViewer is not null || FocusedElement() is not DependencyObject focused
            || e.Handled && !(e.Key == VirtualKey.Enter && focused is SelectorItem))
        {
            return;
        }

        bool shift = IsKeyDown(VirtualKey.Shift);
        bool ctrlOrAlt = IsKeyDown(VirtualKey.Control) || IsKeyDown(VirtualKey.Menu);
        if (ctrlOrAlt)
        {
            return;
        }

        List<List<UIElement>> columns = KeyboardColumns();
        int column = ColumnOf(focused, columns);
        if (column < 0)
        {
            return;
        }

        switch (e.Key)
        {
            case VirtualKey.F6:
            {
                int next = (column + (shift ? columns.Count - 1 : 1)) % columns.Count;
                e.Handled = MoveToColumn(columns, column, next, focused);
                break;
            }

            // Enter on a row of a section's list: into what the row opened (a chat — its message box).
            case VirtualKey.Enter when !shift && focused is SelectorItem && column >= 1 && column + 1 < columns.Count:
                e.Handled = MoveToColumn(columns, column, column + 1, focused, preferEntry: true);
                break;

            // Esc in the content: back to the list it came from.
            case VirtualKey.Escape when column >= 2:
                e.Handled = MoveToColumn(columns, column, column - 1, focused);
                break;
        }
    }

    /// The rail, then the open section's columns left to right.
    private List<List<UIElement>> KeyboardColumns()
    {
        List<List<UIElement>> columns = [[AuthenticatedNavigationView]];
        if (FindVisible<Features.Shared.RailSplitter>(AuthenticatedContentHost) is not { } splitter
            || VisualTreeHelper.GetParent(splitter) is not Grid grid)
        {
            return columns;
        }

        int count = Math.Max(1, grid.ColumnDefinitions.Count);
        for (int index = 0; index < count; index++)
        {
            List<UIElement> parts = grid.Children
                .Where(child => child is not Features.Shared.RailSplitter
                    && child.Visibility == Visibility.Visible
                    && Grid.GetColumn((FrameworkElement)child) == index)
                .ToList();
            if (parts.Count > 0)
            {
                columns.Add(parts);
                // A chat's side page (the contact's, the group's) stands to the right of the chat inside
                // the same section column: a column of its own for the keys.
                foreach (UIElement part in parts)
                {
                    foreach (FrameworkElement side in FindAllVisible<FrameworkElement>(part)
                                 .Where(element => SidePanelNames.Contains(element.Name) && element.ActualWidth > 0))
                    {
                        columns.Add([side]);
                    }
                }
            }
        }

        return columns;
    }

    private bool MoveToColumn(List<List<UIElement>> columns, int from, int to, DependencyObject focused, bool preferEntry = false)
    {
        if (to < 0 || to >= columns.Count || to == from)
        {
            return false;
        }

        if (focused is UIElement leaving)
        {
            keyboardColumnLastFocus[columns[from][0]] = new WeakReference<UIElement>(leaving);
        }

        foreach (UIElement candidate in ColumnEntries(columns[to], preferEntry))
        {
            if (candidate is Control control && control.Focus(FocusState.Keyboard))
            {
                return true;
            }
        }

        return false;
    }

    /// Where a column is entered, best first: the rail at the open section; a list at its chosen row;
    /// where it was left; a message box; the first thing that takes the focus.
    private IEnumerable<UIElement> ColumnEntries(List<UIElement> column, bool preferEntry)
    {
        if (column[0] == AuthenticatedNavigationView)
        {
            if (AuthenticatedNavigationView.SelectedItem is { } current)
            {
                yield return current;
            }

            yield break;
        }

        // A list's chosen row comes first: it is what the column shows open.
        foreach (UIElement part in column)
        {
            foreach (ListViewBase list in FindAllVisible<ListViewBase>(part))
            {
                if (list.SelectionMode != ListViewSelectionMode.None && list.SelectedItem is { } chosen
                    && list.ContainerFromItem(chosen) is UIElement chosenRow)
                {
                    yield return chosenRow;
                }
            }
        }

        if (!preferEntry && keyboardColumnLastFocus.TryGetValue(column[0], out var weak)
            && weak.TryGetTarget(out UIElement? last) && last.XamlRoot is not null && IsShownAndEnabled(last))
        {
            yield return last;
        }

        foreach (UIElement part in column)
        {
            // A list is entered at its chosen row, or its first.
            foreach (ListViewBase list in FindAllVisible<ListViewBase>(part))
            {
                if (list.SelectionMode == ListViewSelectionMode.None || list.Items.Count == 0)
                {
                    continue;
                }

                object? item = list.SelectedItem ?? list.Items[0];
                if (list.ContainerFromItem(item) is UIElement row)
                {
                    yield return row;
                }
            }

            // A conversation is entered at its message box. A group opens over the 1:1 chat, whose
            // (hidden) box is still in the tree: every box is tried, the one that takes the focus wins.
            foreach (Features.Shared.MessageComposer composer in FindAllVisible<Features.Shared.MessageComposer>(part))
            {
                yield return composer.Input;
            }

            foreach (Control control in FindAllVisible<Control>(part))
            {
                if (control.IsTabStop && control.IsEnabled && control.ActualWidth > 0 && control.ActualHeight > 0)
                {
                    yield return control;
                }
            }
        }
    }

    // Beside means on the same line and on that side: the framework's own search also takes a control
    // further up or down the page (a switch three rows above, scrolled out of sight).
    private static bool OnOneRow(UIElement here, UIElement beside, bool toTheRight)
    {
        if (here.XamlRoot?.Content is not UIElement root)
        {
            return false;
        }

        global::Windows.Foundation.Rect a = here.TransformToVisual(root).TransformBounds(new global::Windows.Foundation.Rect(0, 0, here.ActualSize.X, here.ActualSize.Y));
        global::Windows.Foundation.Rect b = beside.TransformToVisual(root).TransformBounds(new global::Windows.Foundation.Rect(0, 0, beside.ActualSize.X, beside.ActualSize.Y));
        bool sameLine = Math.Min(a.Bottom, b.Bottom) - Math.Max(a.Top, b.Top) > Math.Min(a.Height, b.Height) / 2;
        bool onThatSide = toTheRight ? b.Left >= a.Right - 1 : b.Right <= a.Left + 1;
        return sameLine && onThatSide;
    }

    private DependencyObject? FocusedElement()
        => Content is UIElement { XamlRoot: { } root } ? FocusManager.GetFocusedElement(root) as DependencyObject : null;

    private static int ColumnOf(DependencyObject focused, List<List<UIElement>> columns)
    {
        // From the last: a side page lies inside the chat's column and is a column of its own.
        for (int index = columns.Count - 1; index >= 0; index--)
        {
            if (columns[index].Any(part => IsInside(focused, part)))
            {
                return index;
            }
        }

        return -1;
    }

    /// Does the focused control need this arrow itself? A closed drop-down does not: its value changes
    /// only open (Enter, Space, Alt+Down), so the arrows walk past it (owner, 2026-12-15: it held the
    /// focus and only changed its value). A one-line text box gives up Up and Down; any text box gives
    /// up Left with the caret at the start and Right at the end; a box of several lines gives up Up at the
    /// start and Down at the end.
    private static bool KeepsArrow(DependencyObject focused, VirtualKey key)
    {
        bool vertical = key is VirtualKey.Up or VirtualKey.Down;
        switch (focused)
        {
            case ComboBox:
                return false;
            case TextBox box:
                if (IsInsideType<AutoSuggestBox>(box) || IsInsideType<NumberBox>(box))
                {
                    return vertical || !CaretAtEdge(box, key);
                }

                // A box of several lines keeps Up and Down for its lines, but not past its first and last.
                if (vertical)
                {
                    return box.AcceptsReturn && !CaretAtEdge(box, key == VirtualKey.Up ? VirtualKey.Left : VirtualKey.Right);
                }

                return !CaretAtEdge(box, key);
            case PasswordBox:
                return !vertical;
            case RichEditBox or Slider or RadioButton or GridViewItem or CalendarDatePicker or TimePicker or DatePicker:
                return true;
            default:
                return IsInsideType<ComboBox>(focused);
        }
    }

    private static bool CaretAtEdge(TextBox box, VirtualKey key) => box.SelectionLength == 0
        && (key == VirtualKey.Left ? box.SelectionStart == 0 : box.SelectionStart >= (box.Text?.Length ?? 0));

    private static bool IsInside(DependencyObject node, UIElement ancestor)
    {
        for (DependencyObject? up = node; up is not null; up = VisualTreeHelper.GetParent(up))
        {
            if (ReferenceEquals(up, ancestor))
            {
                return true;
            }
        }

        return false;
    }

    private static bool IsInsideType<T>(DependencyObject node) where T : class
    {
        for (DependencyObject? up = VisualTreeHelper.GetParent(node); up is not null; up = VisualTreeHelper.GetParent(up))
        {
            if (up is T)
            {
                return true;
            }
        }

        return false;
    }

    private static bool IsShownAndEnabled(UIElement element)
    {
        if (element is Control { IsEnabled: false })
        {
            return false;
        }

        for (DependencyObject? up = element; up is not null; up = VisualTreeHelper.GetParent(up))
        {
            if (up is UIElement { Visibility: Visibility.Collapsed })
            {
                return false;
            }
        }

        return true;
    }

    private static IEnumerable<T> FindAllVisible<T>(DependencyObject node) where T : class
    {
        // Collapsed only: a conversation fades in when it opens, and its opacity is 0 for a moment.
        if (node is UIElement { Visibility: Visibility.Collapsed })
        {
            yield break;
        }

        if (node is T hit)
        {
            yield return hit;
        }

        int count = VisualTreeHelper.GetChildrenCount(node);
        for (int index = 0; index < count; index++)
        {
            foreach (T found in FindAllVisible<T>(VisualTreeHelper.GetChild(node, index)))
            {
                yield return found;
            }
        }
    }

    private static T? FindVisible<T>(DependencyObject node) where T : class
    {
        if (node is UIElement { Visibility: Visibility.Collapsed })
        {
            return null;
        }

        if (node is T hit)
        {
            return hit;
        }

        int count = VisualTreeHelper.GetChildrenCount(node);
        for (int index = 0; index < count; index++)
        {
            if (FindVisible<T>(VisualTreeHelper.GetChild(node, index)) is { } found)
            {
                return found;
            }
        }

        return null;
    }

    private static bool IsKeyDown(VirtualKey key)
        => InputKeyboardSource.GetKeyStateForCurrentThread(key).HasFlag(CoreVirtualKeyStates.Down);

    private static bool AnyModifierDown()
        => IsKeyDown(VirtualKey.Shift) || IsKeyDown(VirtualKey.Control) || IsKeyDown(VirtualKey.Menu);
}
