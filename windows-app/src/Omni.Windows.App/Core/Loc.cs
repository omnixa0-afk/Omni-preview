using System;
using System.Collections.Generic;
using System.Globalization;
using System.Runtime.InteropServices;
using System.IO;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Controls.Primitives;
using Microsoft.UI.Xaml.Documents;
using Microsoft.UI.Xaml.Markup;

namespace Omni.Windows.App;

/// <summary>
/// The interface language (docs/decisions/languages.md): Russian is the source in code and XAML and the
/// key of the tables; English and German come from Assets/Strings/{en,de}.json inside the exe. A string
/// missing from a table stays Russian. Chosen in Settings → Общие, per device (device-preferences.json,
/// key "language"), applied at once (<see cref="Switch"/>).
/// </summary>
public static class Loc
{
    internal const string PreferenceKey = "language";

    /// The languages offered, in the order of the picker; each one's own name.
    internal static readonly (string Code, string Name)[] Languages =
    [
        ("ru", "Русский"), // as is: each language under its own name
        ("en", "English"),
        ("de", "Deutsch"),
    ];

    private static Dictionary<string, string>? table;

    /// The language this run shows: "ru", "en" or "de".
    internal static string Current { get; private set; } = "ru";

    /// Before any window and any static text: reads the device's choice and its table.
    internal static void Initialize(string appDirectory)
    {
        Use(ReadChoice(appDirectory));
    }

    /// <summary>
    /// The language changed while Omni runs. Raised on the UI thread after <see cref="Current"/> and
    /// the table changed: each window puts its XAML texts again (<see cref="LocTargets.PutAgain(Window)"/>)
    /// and builds again what it built in code (docs/decisions/languages.md, «Смена на лету»).
    /// </summary>
    internal static event Action? Changed;

    /// Show the interface in <paramref name="code"/> from now on. UI thread. The same language again
    /// does nothing.
    internal static void Switch(string code)
    {
        if (code == Current || !Array.Exists(Languages, l => l.Code == code))
        {
            return;
        }

        Use(code);
        // Each window puts its XAML texts again (LocTargets.PutAgain) and rebuilds what it built in code.
        Changed?.Invoke();
    }

    /// <summary>
    /// Texts an element sets in code: <paramref name="apply"/> runs now, again on every language
    /// switch while the element is in the tree, and when it comes back into the tree (it may have
    /// missed a switch). Not held after Unloaded — a closed page goes as before.
    /// </summary>
    internal static void Bind(FrameworkElement element, Action apply)
    {
        apply();
        void OnChanged() => apply();
        element.Loaded += (_, _) =>
        {
            Changed -= OnChanged;
            Changed += OnChanged;
            apply();
        };
        element.Unloaded += (_, _) => Changed -= OnChanged;
        if (element.IsLoaded)
        {
            Changed += OnChanged;
        }
    }

    /// A text code sets once (a constructor's placeholder, a menu or a list item built at start):
    /// put now, and again on a switch while the property still holds it (<see cref="LocTargets.Put"/>).
    /// <paramref name="property"/>: "Text", "Content", "Header", "AutomationProperties.Name", …
    internal static void Put(DependencyObject target, string property, string russian) =>
        LocTargets.Put(target, property, () => T(russian));

    /// The same for a text built from state (a template with values): <paramref name="text"/> is
    /// called now and again on each switch.
    internal static void Put(DependencyObject target, string property, Func<string> text) =>
        LocTargets.Put(target, property, text);

    /// <summary>
    /// A Russian text kept as a key and translated where it is shown (<c>Loc.T(key)</c> there) — for
    /// tables built once, whose texts must follow a language switch. Returns the key itself.
    /// </summary>
    internal static string N(string russian) => russian;

    /// A list item whose text follows the language.
    internal static ComboBoxItem Item(string russian, object tag)
    {
        var item = new ComboBoxItem { Tag = tag };
        Put(item, "Content", russian);
        return item;
    }

    private static void Use(string code)
    {
        Current = code;
        table = code == "ru" ? null : LoadTable(code);
        // Loc.F formats with the current culture: numbers and dates in the language shown.
        CultureInfo.CurrentCulture = Culture;
        CultureInfo.DefaultThreadCurrentCulture = Culture;
        // WinUI's own texts (a text box's Cut/Copy/Paste, scroll bar names for a screen reader) come
        // from its resources in the app language, which is Windows' unless overridden. Controls made
        // from now on take it; those already built keep theirs until rebuilt.
        try
        {
            Microsoft.Windows.Globalization.ApplicationLanguages.PrimaryLanguageOverride = Culture.Name;
        }
        catch (Exception ex) when (ex is COMException or InvalidOperationException or ArgumentException)
        {
            // Not fatal: only WinUI's own few texts stay in Windows' language.
            System.Diagnostics.Debug.WriteLine($"language override failed: {ex.Message}");
        }
    }

    internal static string ReadChoice(string appDirectory)
    {
        try
        {
            string path = Path.Combine(appDirectory, "device-preferences.json");
            if (File.Exists(path)
                && JsonNode.Parse(File.ReadAllText(path)) is JsonObject document
                && document[PreferenceKey] is JsonValue value
                && value.TryGetValue(out string? stored)
                && Array.Exists(Languages, l => l.Code == stored))
            {
                return stored!;
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or JsonException)
        {
            // An unreadable file: Russian, as for every other device preference's default.
        }

        return "ru";
    }

    internal static Dictionary<string, string> LoadTable(string code)
    {
        using Stream? stream = typeof(Loc).Assembly.GetManifestResourceStream($"Omni.Windows.App.Strings.{code}.json");
        if (stream is null)
        {
            return new Dictionary<string, string>(StringComparer.Ordinal);
        }

        return JsonSerializer.Deserialize(stream, LocJsonContext.Default.DictionaryStringString)
            ?? new Dictionary<string, string>(StringComparer.Ordinal);
    }

    /// Dates and numbers in the interface language.
    internal static CultureInfo Culture => CultureInfo.GetCultureInfo(Current switch
    {
        "en" => "en-GB",
        "de" => "de-DE",
        _ => "ru-RU",
    });

    /// «8 октября» / «8 October» / «8. Oktober»; with the year when it is not this one.
    internal static string DayMonth(DateTime day, bool withYear)
    {
        string pattern = Current switch
        {
            "de" => withYear ? "d. MMMM yyyy" : "d. MMMM",
            _ => withYear ? "d MMMM yyyy" : "d MMMM",
        };
        return day.ToString(pattern, Culture);
    }

    /// The text in the interface language; the Russian text is the key.
    public static string T(string russian)
    {
        if (table is null || string.IsNullOrEmpty(russian))
        {
            return russian;
        }

        return table.TryGetValue(russian, out string? translated) && translated.Length > 0 ? translated : russian;
    }

    /// A text with values put in: the key is the Russian template ("Не удалось: {0}").
    public static string F(string russianFormat, params object?[] values) =>
        string.Format(CultureInfo.CurrentCulture, T(russianFormat), values);

    /// The first character of a text the core keeps as template + values (`omni_types::ui_text`).
    internal const char CoreMark = '\uE000';

    /// <summary>
    /// A text from the core, in the language shown now. The core keeps its texts as the Russian
    /// template and its values (`omni_types::ui_text`: the mark, then a JSON array); a value is
    /// shown as is unless it is such a text itself. Anything else is finished text (a member's
    /// words) and comes back unchanged — <see cref="CoreLine"/> for lines the core wrote itself.
    /// </summary>
    internal static string Core(string? text)
    {
        if (string.IsNullOrEmpty(text) || text[0] != CoreMark)
        {
            return text ?? string.Empty;
        }

        try
        {
            using JsonDocument document = JsonDocument.Parse(text.AsMemory(1));
            JsonElement parts = document.RootElement;
            if (parts.ValueKind != JsonValueKind.Array || parts.GetArrayLength() == 0)
            {
                return text[1..];
            }

            string template = parts[0].GetString() ?? string.Empty;
            int count = parts.GetArrayLength() - 1;
            if (count == 0)
            {
                return T(template);
            }

            var values = new object?[count];
            for (int i = 0; i < count; i++)
            {
                values[i] = Core(parts[i + 1].GetString());
            }

            return F(template, values);
        }
        catch (Exception ex) when (ex is JsonException or FormatException or InvalidOperationException)
        {
            // Not one of ours after all: show it as it came, without the mark.
            return text[1..];
        }
    }

    /// The Russian template of a core text (or the text itself, when it has none): for telling one
    /// kind of core text from another without depending on the language shown.
    internal static string CoreTemplate(string? text)
    {
        if (string.IsNullOrEmpty(text) || text[0] != CoreMark)
        {
            return text ?? string.Empty;
        }

        try
        {
            using JsonDocument document = JsonDocument.Parse(text.AsMemory(1));
            return document.RootElement is { ValueKind: JsonValueKind.Array } parts && parts.GetArrayLength() > 0
                ? parts[0].GetString() ?? string.Empty
                : string.Empty;
        }
        catch (JsonException)
        {
            return string.Empty;
        }
    }

    /// A line the core wrote itself (a group's system line): stored before the core kept templates,
    /// it is finished Russian text — translated by the table as a whole.
    internal static string CoreLine(string? text) =>
        !string.IsNullOrEmpty(text) && text[0] == CoreMark ? Core(text) : T(text ?? string.Empty);
}

/// <summary>
/// XAML: <c>Text="{l:Tr Text='Отправить'}"</c> — the Russian text, shown in the interface language.
/// Remembers where it put the text, so a language switch puts it again (<see cref="LocTargets"/>).
/// </summary>
[MarkupExtensionReturnType(ReturnType = typeof(string))]
public sealed partial class Tr : MarkupExtension
{
    public string Text { get; set; } = string.Empty;

    protected override object ProvideValue() => Loc.T(Text);

    protected override object ProvideValue(IXamlServiceProvider serviceProvider)
    {
        if (serviceProvider.GetService(typeof(IProvideValueTarget)) is IProvideValueTarget
            {
                TargetObject: DependencyObject target,
                TargetProperty: ProvideValueTargetProperty property,
            })
        {
            LocTargets.Remember(target, property.Name, property.DeclaringType, Text);
        }
        else
        {
            LocTargets.NoteNoTarget(Text);
        }

        return Loc.T(Text);
    }
}

/// <summary>
/// Where <see cref="Tr"/> put its texts. The keys live on the element itself, in an attached property:
/// a C# wrapper of a XAML element dies with its last C# reference while the element lives on, so a
/// list of weak references lost every element without an x:Name (found on the first switch,
/// 2026-12-14). A switch walks each window's tree (<see cref="PutAgain"/>); an element outside the
/// tree then — a closed menu, a page off screen — catches up when it is loaded again. The setters are
/// written out, not found by reflection: the build is trimmed. A pair no setter knows is kept in
/// <see cref="Unknown"/> — the test channel prints it (<c>loc.unknown</c>), so a new kind of XAML text
/// cannot silently stay in the old language.
/// </summary>
internal static class LocTargets
{
    /// One text put on an element: how to read and set the property, the Russian key, and the value
    /// last put — a switch puts the text again only while the property still holds it. Code that
    /// later wrote its own text there (a live status over a XAML placeholder) keeps it.
    private sealed class Item(Func<DependencyObject, object?> get, Action<DependencyObject, string> set, Func<string> text)
    {
        internal readonly Func<DependencyObject, object?> Get = get;
        internal readonly Action<DependencyObject, string> Set = set;
        internal readonly Func<string> Text = text;
        internal string Last = text();
    }

    /// What one element holds: its texts, and the language they were put in.
    private sealed class Texts
    {
        internal string Language = Loc.Current;
        internal readonly List<Item> Items = [];
    }

    private static readonly DependencyProperty TextsProperty = DependencyProperty.RegisterAttached(
        "OmniLocTexts", typeof(object), typeof(LocTargets), new PropertyMetadata(null));

    private static readonly HashSet<string> UnknownPairs = [];
    private static readonly HashSet<string> NoTargetKeys = [];
    private static int remembered;

    /// The «Element.Property» pairs seen with no setter.
    internal static IReadOnlyCollection<string> Unknown
    {
        get
        {
            lock (UnknownPairs)
            {
                return [.. UnknownPairs];
            }
        }
    }

    /// Texts whose XAML gave no target to remember.
    internal static IReadOnlyCollection<string> NoTarget
    {
        get
        {
            lock (NoTargetKeys)
            {
                return [.. NoTargetKeys];
            }
        }
    }

    /// How many texts were remembered since the start (diagnostics).
    internal static int Count => remembered;

    internal static void NoteNoTarget(string key)
    {
        lock (NoTargetKeys)
        {
            NoTargetKeys.Add(key);
        }
    }

    internal static void Remember(DependencyObject target, string property, Type? declaring, string key) =>
        Remember(target, property, declaring, () => Loc.T(key));

    private static void Remember(DependencyObject target, string property, Type? declaring, Func<string> text)
    {
        if (AccessorFor(target, property, declaring) is not var (get, set))
        {
            lock (UnknownPairs)
            {
                UnknownPairs.Add($"{target.GetType().Name}.{declaring?.Name}.{property}");
            }

            return;
        }

        if (target.GetValue(TextsProperty) is not Texts texts)
        {
            texts = new Texts();
            target.SetValue(TextsProperty, texts);
            if (target is FrameworkElement element)
            {
                element.Loaded += (sender, _) => Refresh((DependencyObject)sender);
            }
        }

        texts.Items.RemoveAll(item => item.Set == set);
        texts.Items.Add(new Item(get, set, text));
        remembered++;
    }

    /// <summary>
    /// A text code sets once (a constructor's placeholder, a menu built at start): put now, and again
    /// on a language switch while the property still holds it. For texts built from state each time
    /// they are shown, plain <see cref="Loc.T"/> is enough.
    /// </summary>
    internal static void Put(DependencyObject target, string property, Func<string> text)
    {
        Remember(target, property, null, text);
        if (target.GetValue(TextsProperty) is Texts texts && texts.Items.Count > 0)
        {
            Item item = texts.Items[^1];
            item.Last = text();
            item.Set(target, item.Last);
            texts.Language = Loc.Current;
        }
    }

    /// <summary>
    /// Put every text under <paramref name="root"/> again, in the language now current. Walks the
    /// visual tree and the logical children too: on a page never shown yet a user control's content,
    /// an expander's body or a closed list's items are not in the visual tree, and such a page would
    /// otherwise keep the old language until its elements are loaded again.
    /// </summary>
    internal static void PutAgain(DependencyObject root)
    {
        var seen = new HashSet<DependencyObject>(ReferenceEqualityComparer.Instance);
        var stack = new Stack<DependencyObject>();
        stack.Push(root);
        while (stack.Count > 0)
        {
            DependencyObject node = stack.Pop();
            if (!seen.Add(node))
            {
                continue;
            }

            Refresh(node);
            int count = Microsoft.UI.Xaml.Media.VisualTreeHelper.GetChildrenCount(node);
            for (int i = 0; i < count; i++)
            {
                stack.Push(Microsoft.UI.Xaml.Media.VisualTreeHelper.GetChild(node, i));
            }

            foreach (DependencyObject child in LogicalChildren(node))
            {
                stack.Push(child);
            }
        }
    }

    private static IEnumerable<DependencyObject> LogicalChildren(DependencyObject node)
    {
        switch (node)
        {
            case Panel panel:
                foreach (UIElement child in panel.Children)
                {
                    yield return child;
                }

                break;
            case Border { Child: { } borderChild }:
                yield return borderChild;
                break;
            case UserControl { Content: { } userContent }:
                yield return userContent;
                break;
            case ItemsControl list:
                foreach (object entry in list.Items)
                {
                    if (entry is DependencyObject item)
                    {
                        yield return item;
                    }
                }

                break;
        }

        // An expander's or a button's body, a scroll viewer's content.
        if (node is ContentControl { Content: DependencyObject content })
        {
            yield return content;
        }

        if (node is Expander { Header: DependencyObject header })
        {
            yield return header;
        }
    }

    /// The window's content and its open popups (dialogs, menus).
    internal static void PutAgain(Window window)
    {
        if (window.Content is not UIElement content)
        {
            return;
        }

        PutAgain(content);
        if (content.XamlRoot is { } root)
        {
            foreach (var popup in Microsoft.UI.Xaml.Media.VisualTreeHelper.GetOpenPopupsForXamlRoot(root))
            {
                if (popup.Child is { } child)
                {
                    PutAgain(child);
                }
            }
        }
    }

    private static void Refresh(DependencyObject target)
    {
        if (target.GetValue(TextsProperty) is not Texts texts || texts.Language == Loc.Current)
        {
            return;
        }

        texts.Language = Loc.Current;
        foreach (Item item in texts.Items)
        {
            if (!Equals(item.Get(target) as string ?? item.Get(target)?.ToString(), item.Last))
            {
                continue;
            }

            item.Last = item.Text();
            item.Set(target, item.Last);
            if (target is ComboBoxItem comboItem)
            {
                ShowInSelectionBox(comboItem, item.Last);
            }
        }
    }

    /// <summary>
    /// A combo box shows a copy of its selected item's text (SelectionBoxItem, set only when the
    /// selection changes), so a new text on the selected item does not reach the box. Selecting it
    /// again would run the box's handlers — some of them reconnect the network — so instead the
    /// box's own presenter gets the text, and gives it back to its template binding at the next real
    /// selection.
    /// </summary>
    // A combo box whose selection box waits for a text: the text, kept until the box is shown. One
    // waiting handler per box however many switches come first — a handler per switch piled up.
    private static readonly DependencyProperty PendingBoxTextProperty = DependencyProperty.RegisterAttached(
        "OmniLocPendingBoxText", typeof(string), typeof(LocTargets), new PropertyMetadata(null));

    // The box shows a text of ours until the next real selection: one handler gives it back.
    private static readonly DependencyProperty BoxTextPutProperty = DependencyProperty.RegisterAttached(
        "OmniLocBoxTextPut", typeof(bool), typeof(LocTargets), new PropertyMetadata(false));

    private static void ShowInSelectionBox(ComboBoxItem item, string text)
    {
        if (ItemsControl.ItemsControlFromItemContainer(item) is not ComboBox combo || !ReferenceEquals(combo.SelectedItem, item))
        {
            return;
        }

        if (FindPresenter(combo) is not ContentPresenter presenter)
        {
            // On a page not shown yet the box has no template: put the text when it is first shown
            // (Loaded, then after the box's own first pass — it fills its presenter itself then).
            bool waiting = combo.GetValue(PendingBoxTextProperty) is string;
            combo.SetValue(PendingBoxTextProperty, text);
            if (!waiting)
            {
                combo.Loaded += OnShown;
            }

            return;
        }

        presenter.Content = text;
        if (!(bool)combo.GetValue(BoxTextPutProperty))
        {
            combo.SetValue(BoxTextPutProperty, true);
            combo.SelectionChanged += GiveBack;
        }
    }

    private static void OnShown(object sender, RoutedEventArgs e)
    {
        var combo = (ComboBox)sender;
        combo.Loaded -= OnShown;
        combo.DispatcherQueue.TryEnqueue(Microsoft.UI.Dispatching.DispatcherQueuePriority.Low, () =>
        {
            if (combo.GetValue(PendingBoxTextProperty) is not string text)
            {
                return;
            }

            combo.ClearValue(PendingBoxTextProperty);
            if (combo.SelectedItem is ComboBoxItem item && FindPresenter(combo) is not null)
            {
                ShowInSelectionBox(item, text);
            }
        });
    }

    private static void GiveBack(object sender, SelectionChangedEventArgs e)
    {
        var combo = (ComboBox)sender;
        combo.SelectionChanged -= GiveBack;
        combo.ClearValue(BoxTextPutProperty);
        combo.ClearValue(PendingBoxTextProperty);
        FindPresenter(combo)?.ClearValue(ContentPresenter.ContentProperty);
    }

    // The selection box of WinUI's ComboBox template: the ContentPresenter named "ContentPresenter".
    private static ContentPresenter? FindPresenter(DependencyObject parent)
    {
        int count = Microsoft.UI.Xaml.Media.VisualTreeHelper.GetChildrenCount(parent);
        for (int i = 0; i < count; i++)
        {
            DependencyObject child = Microsoft.UI.Xaml.Media.VisualTreeHelper.GetChild(parent, i);
            if (child is ContentPresenter { Name: "ContentPresenter" } presenter)
            {
                return presenter;
            }

            if (child is not Popup && FindPresenter(child) is { } found)
            {
                return found;
            }
        }

        return null;
    }

    // Every pair the XAML uses (2026-12-14): Text, Content, Header, Description, PlaceholderText,
    // Caption, OnContent, OffContent, Label, Title, AutomationProperties.Name, ToolTipService.ToolTip.
    // A delegate pair is made once per kind (static lambdas), not per element.
    private static (Func<DependencyObject, object?> Get, Action<DependencyObject, string> Set)? AccessorFor(
        DependencyObject target, string property, Type? declaring)
    {
        if (declaring == typeof(AutomationProperties) && property == "Name" || property == "AutomationProperties.Name")
        {
            return (static o => AutomationProperties.GetName(o), static (o, v) => AutomationProperties.SetName(o, v));
        }

        if (declaring == typeof(ToolTipService) && property == "ToolTip" || property == "ToolTipService.ToolTip")
        {
            return (static o => ToolTipService.GetToolTip(o), static (o, v) => ToolTipService.SetToolTip(o, v));
        }

        return (property, target) switch
        {
            ("Text", TextBlock) => (static o => ((TextBlock)o).Text, static (o, v) => ((TextBlock)o).Text = v),
            ("Text", Run) => (static o => ((Run)o).Text, static (o, v) => ((Run)o).Text = v),
            ("Text", SelectorBarItem) => (static o => ((SelectorBarItem)o).Text, static (o, v) => ((SelectorBarItem)o).Text = v),
            ("Text", MenuFlyoutItem) => (static o => ((MenuFlyoutItem)o).Text, static (o, v) => ((MenuFlyoutItem)o).Text = v),
            ("Text", TextBox) => (static o => ((TextBox)o).Text, static (o, v) => ((TextBox)o).Text = v),
            ("Content", ContentControl) => (static o => ((ContentControl)o).Content, static (o, v) => ((ContentControl)o).Content = v),
            ("Header", Features.Shared.SettingRow) => (static o => ((Features.Shared.SettingRow)o).Header, static (o, v) => ((Features.Shared.SettingRow)o).Header = v),
            ("Header", Expander) => (static o => ((Expander)o).Header, static (o, v) => ((Expander)o).Header = v),
            ("Header", PivotItem) => (static o => ((PivotItem)o).Header, static (o, v) => ((PivotItem)o).Header = v),
            ("Header", TextBox) => (static o => ((TextBox)o).Header, static (o, v) => ((TextBox)o).Header = v),
            ("Header", PasswordBox) => (static o => ((PasswordBox)o).Header, static (o, v) => ((PasswordBox)o).Header = v),
            ("Header", ComboBox) => (static o => ((ComboBox)o).Header, static (o, v) => ((ComboBox)o).Header = v),
            ("Header", ToggleSwitch) => (static o => ((ToggleSwitch)o).Header, static (o, v) => ((ToggleSwitch)o).Header = v),
            ("Description", Features.Shared.SettingRow) => (static o => ((Features.Shared.SettingRow)o).Description, static (o, v) => ((Features.Shared.SettingRow)o).Description = v),
            ("PlaceholderText", TextBox) => (static o => ((TextBox)o).PlaceholderText, static (o, v) => ((TextBox)o).PlaceholderText = v),
            ("PlaceholderText", PasswordBox) => (static o => ((PasswordBox)o).PlaceholderText, static (o, v) => ((PasswordBox)o).PlaceholderText = v),
            ("PlaceholderText", ComboBox) => (static o => ((ComboBox)o).PlaceholderText, static (o, v) => ((ComboBox)o).PlaceholderText = v),
            ("PlaceholderText", AutoSuggestBox) => (static o => ((AutoSuggestBox)o).PlaceholderText, static (o, v) => ((AutoSuggestBox)o).PlaceholderText = v),
            ("Caption", Features.Calls.CallButton) => (static o => ((Features.Calls.CallButton)o).Caption, static (o, v) => ((Features.Calls.CallButton)o).Caption = v),
            ("OnContent", ToggleSwitch) => (static o => ((ToggleSwitch)o).OnContent, static (o, v) => ((ToggleSwitch)o).OnContent = v),
            ("OffContent", ToggleSwitch) => (static o => ((ToggleSwitch)o).OffContent, static (o, v) => ((ToggleSwitch)o).OffContent = v),
            ("Label", Features.Shared.ShellRailItem) => (static o => ((Features.Shared.ShellRailItem)o).Label, static (o, v) => ((Features.Shared.ShellRailItem)o).Label = v),
            ("Title", InfoBar) => (static o => ((InfoBar)o).Title, static (o, v) => ((InfoBar)o).Title = v),
            _ => null,
        };
    }
}

[System.Text.Json.Serialization.JsonSerializable(typeof(Dictionary<string, string>))]
internal sealed partial class LocJsonContext : System.Text.Json.Serialization.JsonSerializerContext
{
}
