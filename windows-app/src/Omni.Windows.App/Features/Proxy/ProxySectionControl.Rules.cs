using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Proxy;

// «Правила» (docs/decisions/proxy-rules-on-the-client.md): the ordered rules of this device's local
// proxy. The first enabled rule that matches decides; «Всё остальное» decides the rest. The list is
// edited here as a draft and saved whole; the core checks it and puts it in force at once.
public sealed partial class ProxySectionControl
{
    private sealed class RuleDraft
    {
        public bool Enabled { get; set; } = true;
        public string Name { get; set; } = string.Empty;
        public string Lines { get; set; } = string.Empty;
        public string Action { get; set; } = "via_friend";
        public bool Expanded { get; set; }
        public List<string> Errors { get; } = new();

        public List<string> Entries => Lines
            .Split('\n')
            .Select(line => line.Trim())
            .Where(line => line.Length > 0)
            .ToList();
    }

    private readonly List<RuleDraft> rules = new();
    private string otherwise = "via_friend";
    private bool rulesLoaded;
    private bool rulesDirty;
    private string rulesFilter = string.Empty;
    private readonly StackPanel rulesList = new() { Spacing = 6 };
    private readonly TextBlock rulesState = new() { Opacity = 0.75, TextWrapping = TextWrapping.Wrap };

    private static (string Tag, string Text)[] Actions =>
    new (string Tag, string Text)[]
    {
        ("via_friend", Loc.T("Через друга")),
        ("direct", Loc.T("Напрямую")),
        ("block", Loc.T("Блокировать")),
    };

    internal static string ActionText(string action)
        => Actions.FirstOrDefault(a => a.Tag == action).Text ?? action;

    /// The rule's title: its name, or «Быстрый список · Записей: N».
    private static string RuleTitle(RuleDraft rule)
        => string.IsNullOrWhiteSpace(rule.Name) ? Loc.F("Быстрый список · Записей: {0}", rule.Entries.Count) : rule.Name.Trim();

    private void BuildRulesTab()
    {
        RulesPanel.Children.Clear();
        RulesPanel.Children.Add(Note(Loc.T("Куда идёт каждое соединение через этот прокси: через друга, напрямую с этого устройства или никуда. Срабатывает первое подходящее правило сверху.")));

        TextBox filter = new() { PlaceholderText = Loc.T("Фильтр"), Width = 320, HorizontalAlignment = HorizontalAlignment.Left, Text = rulesFilter };
        AutomationProperties_SetId(filter, "ProxyRulesFilter");
        filter.TextChanged += (_, _) =>
        {
            rulesFilter = filter.Text;
            RenderRules();
        };
        RulesPanel.Children.Add(filter);
        RulesPanel.Children.Add(rulesList);

        Button add = new() { Content = Loc.T("Добавить правило") };
        AutomationProperties_SetId(add, "ProxyRuleAdd");
        add.Click += (_, _) =>
        {
            rules.Add(new RuleDraft { Expanded = true });
            rulesFilter = string.Empty;
            filter.Text = string.Empty;
            MarkRulesDirty();
        };
        Button save = new() { Content = Loc.T("Сохранить"), Style = (Style)Application.Current.Resources["AccentButtonStyle"] };
        AutomationProperties_SetId(save, "ProxyRulesSave");
        save.Click += (_, _) => _ = SaveRulesAsync();
        Button revert = new() { Content = Loc.T("Вернуть как было") };
        revert.Click += (_, _) => _ = LoadRulesAsync();
        RulesPanel.Children.Add(Row(add, save, revert));
        RulesPanel.Children.Add(rulesState);
        RulesPanel.Children.Add(Note(Loc.T("Строки одного вида — любая из них; разных видов — все сразу: «geosite:youtube» и «network:udp» в одном правиле — это QUIC к YouTube. Без вида строка — имя (files.example), имя со всем под ним (.example), адрес или сеть.")));

        RulesPanel.Children.Add(Heading(Loc.T("Списки сайтов и адресов")));
        RulesPanel.Children.Add(geoListsHost);
        Button refreshLists = new() { Content = Loc.T("Обновить списки") };
        AutomationProperties_SetId(refreshLists, "ProxyListsRefresh");
        refreshLists.Click += (_, _) => _ = LoadGeoListsAsync(refresh: true);
        RulesPanel.Children.Add(refreshLists);

        RulesPanel.Children.Add(Heading(Loc.T("Проверить назначение")));
        TextBox target = new() { PlaceholderText = Loc.T("site.example:443 или 203.0.113.7"), Width = 260 };
        AutomationProperties_SetId(target, "ProxyRulesCheckTarget");
        ComboBox network = new() { MinWidth = 90 };
        network.Items.Add(new ComboBoxItem { Content = "TCP", Tag = "tcp" });
        network.Items.Add(new ComboBoxItem { Content = "UDP", Tag = "udp" });
        network.SelectedIndex = 0;
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(network, Loc.T("Протокол"));
        TextBox program = new() { PlaceholderText = Loc.T("программа, если важна"), Width = 200 };
        AutomationProperties_SetId(program, "ProxyRulesCheckProgram");
        TextBlock answer = new() { TextWrapping = TextWrapping.Wrap, VerticalAlignment = VerticalAlignment.Center };
        Button check = new() { Content = Loc.T("Проверить") };
        AutomationProperties_SetId(check, "ProxyRulesCheck");
        check.Click += async (_, _) => answer.Text = await CheckDestinationAsync(
            target.Text,
            (network.SelectedItem as ComboBoxItem)?.Tag as string ?? "tcp",
            program.Text);
        RulesPanel.Children.Add(Row(target, network, program, check));
        RulesPanel.Children.Add(answer);
        RulesPanel.Children.Add(Note(Loc.T("Проверяет сохранённые правила, без запросов в сеть.")));
        RenderRules();
    }

    private readonly StackPanel geoListsHost = new() { Spacing = 4 };
    private readonly DispatcherTimer geoListsTimer = new() { Interval = TimeSpan.FromSeconds(2) };
    private bool geoListsTimerWired;

    /// Show the lists the saved rules name; while one is loading, look again every 2 s.
    private async Task LoadGeoListsAsync(bool refresh = false)
    {
        if (bridge is not { IsInitialized: true })
        {
            return;
        }
        if (!geoListsTimerWired)
        {
            geoListsTimer.Tick += (_, _) => _ = LoadGeoListsAsync();
            geoListsTimerWired = true;
        }
        try
        {
            RustBridge b = bridge;
            List<ProxyGeoListRecord> lists = await Task.Run(() => refresh ? b.RefreshProxyLists() : b.GetProxyLists());
            RenderGeoLists(lists);
            if (lists.Any(list => list.State == "loading") && Visibility == Visibility.Visible)
            {
                geoListsTimer.Start();
            }
            else
            {
                geoListsTimer.Stop();
            }
        }
        catch (Exception ex)
        {
            geoListsTimer.Stop();
            ShowError(ex.Message);
        }
    }

    private void RenderGeoLists(List<ProxyGeoListRecord> lists)
    {
        geoListsHost.Children.Clear();
        if (lists.Count == 0)
        {
            geoListsHost.Children.Add(Note(Loc.T("Правила не используют списки. Строка geosite:youtube или geoip:ru загрузит свой список сама после сохранения; раз в неделю он обновляется.")));
            return;
        }
        foreach (ProxyGeoListRecord list in lists)
        {
            string name = (list.Kind == "ip" ? "geoip:" : "geosite:") + list.Code;
            string state = list.State switch
            {
                "loading" => Loc.T("загружается…"),
                "failed" => Loc.T("не загрузился") + (string.IsNullOrWhiteSpace(list.Error) ? string.Empty : $": {ListErrorText(list.Error)}") + Loc.T(". Пока его нет, строка ничего не выбирает."),
                _ => $"{list.Entries:N0} {(list.Kind == "ip" ? Loc.T("сетей") : Loc.T("имён"))}"
                    + (list.UpdatedUnixMs is long at ? Loc.F(", обновлён {0:dd.MM HH:mm}", DateTimeOffset.FromUnixTimeMilliseconds(at).LocalDateTime) : string.Empty),
            };
            TextBlock row = new() { Text = $"{name} — {state}", TextWrapping = TextWrapping.Wrap, Opacity = 0.85 };
            if (list.State == "failed")
            {
                row.Foreground = (Brush)Application.Current.Resources["SystemFillColorCriticalBrush"];
                row.Opacity = 1;
            }
            geoListsHost.Children.Add(row);
        }
    }

    /// A list fetch's failure in the user's words (the core's text is technical).
    private static string ListErrorText(string error) => error switch
    {
        _ when error.Contains("404", StringComparison.Ordinal) => Loc.T("такого списка нет"),
        _ when error.Contains("too large", StringComparison.OrdinalIgnoreCase) => Loc.T("список слишком большой"),
        _ when error.Contains("empty", StringComparison.OrdinalIgnoreCase) => Loc.T("список пуст"),
        _ => Loc.T("нет связи с сайтом списков"),
    };

    private async Task LoadRulesAsync()
    {
        if (bridge is not { IsInitialized: true })
        {
            return;
        }
        try
        {
            RustBridge b = bridge;
            ProxyRulesRecord saved = await Task.Run(b.GetProxyRules);
            rules.Clear();
            rules.AddRange(saved.Rules.Select(rule => new RuleDraft
            {
                Enabled = rule.Enabled,
                Name = rule.Name ?? string.Empty,
                Lines = string.Join("\n", rule.Entries),
                Action = rule.Action,
            }));
            otherwise = saved.Otherwise;
            rulesLoaded = true;
            rulesDirty = false;
            rulesState.Text = string.Empty;
            RenderRules();
            _ = LoadGeoListsAsync();
            _ = LoadRecentAsync();
        }
        catch (Exception ex)
        {
            ShowError(ex.Message);
        }
    }

    private async Task SaveRulesAsync()
    {
        if (bridge is not { IsInitialized: true } || !rulesLoaded)
        {
            return;
        }
        foreach (RuleDraft rule in rules)
        {
            rule.Errors.Clear();
        }
        ProxyRulesRecord draft = new(
            rules.Select(rule => new ProxyRuleRecord(
                rule.Enabled,
                string.IsNullOrWhiteSpace(rule.Name) ? null : rule.Name.Trim(),
                rule.Entries,
                rule.Action)).ToList(),
            otherwise);
        try
        {
            RustBridge b = bridge;
            await Task.Run(() => b.SetProxyRules(draft));
            rulesDirty = false;
            rulesState.Text = Loc.T("Сохранено. Новые правила уже действуют.");
            ProxyErrorBar.IsOpen = false;
            _ = LoadGeoListsAsync();
        }
        catch (RustValidationException ex)
        {
            List<string> general = new();
            foreach (RustBridge.RustRuleError error in ex.Errors)
            {
                string text = RuleErrorText(error.Message);
                if (error.RuleIndex is int index && index >= 0 && index < rules.Count)
                {
                    rules[index].Errors.Add(error.LineIndex is int line ? Loc.F("Строка {0}: {1}", RuleLineNumber(rules[index], line), text) : text);
                    rules[index].Expanded = true;
                }
                else
                {
                    general.Add(text);
                }
            }
            rulesState.Text = general.Count > 0 ? string.Join(" ", general) : Loc.T("Не сохранено: исправьте отмеченные строки.");
        }
        catch (Exception ex)
        {
            ShowError(ex.Message);
        }
        RenderRules();
    }

    /// The editor's line number (from 1) of the `index`-th sent line: blank lines are not sent.
    private static int RuleLineNumber(RuleDraft rule, int index)
    {
        string[] lines = rule.Lines.Split('\n');
        int sent = -1;
        for (int i = 0; i < lines.Length; i++)
        {
            if (lines[i].Trim().Length > 0 && ++sent == index)
            {
                return i + 1;
            }
        }
        return index + 1;
    }

    /// The core's reason for a refused place, in the user's words.
    internal static string RuleErrorText(string message) => message switch
    {
        "not a valid name" => Loc.T("не похоже на имя, адрес или сеть"),
        "not a valid network" => Loc.T("не похоже на адрес или сеть"),
        "not a valid port" => Loc.T("порт — число от 1 до 65535 или диапазон, например 5000-6000"),
        "not tcp or udp" => Loc.T("после network: — tcp или udp"),
        "not a valid keyword" => Loc.T("после keyword: — часть имени, например video"),
        "not a valid program" => Loc.T("после process: — имя программы, например chrome.exe"),
        "not a valid list code" => Loc.T("не похоже на название списка (ru, youtube, category-ads-all)"),
        "write this network in its IPv4 form" => Loc.T("запишите эту сеть в виде IPv4"),
        _ when message.StartsWith("longer than", StringComparison.Ordinal) => Loc.T("слишком длинная строка"),
        _ when message.StartsWith("a name longer than", StringComparison.Ordinal) => Loc.T("слишком длинное имя правила"),
        _ when message.EndsWith("lines in all", StringComparison.Ordinal) => Loc.T("слишком много строк во всех правилах (до 50 000)"),
        _ when message.EndsWith("rules", StringComparison.Ordinal) => Loc.T("слишком много правил (до 200)"),
        _ when message.EndsWith("lines", StringComparison.Ordinal) => Loc.T("слишком много строк в правиле (до 10 000)"),
        _ => message,
    };

    private async Task<string> CheckDestinationAsync(string target, string network, string program)
    {
        if (bridge is not { IsInitialized: true } || string.IsNullOrWhiteSpace(target))
        {
            return string.Empty;
        }
        try
        {
            RustBridge b = bridge;
            string? named = string.IsNullOrWhiteSpace(program) ? null : program.Trim();
            ProxyDestinationCheckRecord result = await Task.Run(() => b.CheckProxyDestination(target.Trim(), network, named));
            string rule = result.RuleIndex is int index
                ? Loc.F("Правило {0}", index + 1) + (string.IsNullOrWhiteSpace(result.RuleName) ? string.Empty : $" «{result.RuleName}»")
                : Loc.T("Всё остальное");
            return $"{rule} → {ActionText(result.Action)}" + (rulesDirty ? Loc.T(" (по сохранённым правилам)") : string.Empty);
        }
        catch (Exception)
        {
            return Loc.T("Не похоже на имя или адрес.");
        }
    }

    private void MarkRulesDirty()
    {
        rulesDirty = true;
        rulesState.Text = Loc.T("Есть несохранённые изменения.");
        RenderRules();
    }

    private bool RuleShown(RuleDraft rule)
    {
        if (string.IsNullOrWhiteSpace(rulesFilter))
        {
            return true;
        }
        string needle = rulesFilter.Trim();
        return rule.Name.Contains(needle, StringComparison.OrdinalIgnoreCase)
            || rule.Lines.Contains(needle, StringComparison.OrdinalIgnoreCase);
    }

    private void RenderRules()
    {
        rulesList.Children.Clear();
        if (!rulesLoaded)
        {
            rulesList.Children.Add(Note(Loc.T("Загружаем…")));
            return;
        }
        for (int i = 0; i < rules.Count; i++)
        {
            if (RuleShown(rules[i]))
            {
                rulesList.Children.Add(RuleCard(i));
            }
        }

        ComboBox rest = ActionBox(otherwise, chosen =>
        {
            otherwise = chosen;
            MarkRulesDirty();
        });
        AutomationProperties_SetId(rest, "ProxyRulesOtherwise");
        rulesList.Children.Add(Card(Row(
            new TextBlock { Text = Loc.T("Всё остальное"), VerticalAlignment = VerticalAlignment.Center, Width = 300 },
            rest)));
    }

    private UIElement RuleCard(int index)
    {
        RuleDraft rule = rules[index];
        StackPanel body = new() { Spacing = 6 };

        CheckBox enabled = new() { IsChecked = rule.Enabled, MinWidth = 0 };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(enabled, Loc.F("Правило {0} включено", index + 1));
        enabled.Click += (_, _) =>
        {
            rule.Enabled = enabled.IsChecked == true;
            MarkRulesDirty();
        };
        TextBlock title = new()
        {
            Text = $"{index + 1}. {RuleTitle(rule)}",
            VerticalAlignment = VerticalAlignment.Center,
            Width = 260,
            TextTrimming = TextTrimming.CharacterEllipsis,
            Opacity = rule.Enabled ? 1 : 0.6,
        };
        ComboBox action = ActionBox(rule.Action, chosen =>
        {
            rule.Action = chosen;
            MarkRulesDirty();
        });
        Button up = new() { Content = "↑", IsEnabled = index > 0 };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(up, Loc.T("Выше"));
        up.Click += (_, _) => Move(index, -1);
        Button down = new() { Content = "↓", IsEnabled = index < rules.Count - 1 };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(down, Loc.T("Ниже"));
        down.Click += (_, _) => Move(index, 1);
        Button edit = new() { Content = rule.Expanded ? Loc.T("Свернуть") : Loc.T("Изменить") };
        edit.Click += (_, _) =>
        {
            rule.Expanded = !rule.Expanded;
            RenderRules();
        };
        Button remove = new() { Content = Loc.T("Удалить") };
        remove.Click += (_, _) =>
        {
            rules.RemoveAt(index);
            MarkRulesDirty();
        };
        body.Children.Add(Row(enabled, title, action, up, down, edit, remove));
        // geoip: is checked against an address; a browser sends the site's name, which the core does
        // not resolve for it (that would be a DNS query outside the proxy), so such a rule misses it.
        TextBlock geoHint = Note(Loc.T("geoip: сверяется только с адресом. Браузер присылает имя сайта, и это правило его не поймает. Добавьте сюда строку с именами, например geosite:category-ru для geoip:ru."));
        geoHint.Visibility = NeedsGeoHint(rule) ? Visibility.Visible : Visibility.Collapsed;
        body.Children.Add(geoHint);

        if (rule.Expanded)
        {
            TextBox name = new() { Header = Loc.T("Имя (необязательно)"), Text = rule.Name, Width = 320, HorizontalAlignment = HorizontalAlignment.Left };
            name.TextChanged += (_, _) =>
            {
                rule.Name = name.Text;
                rulesDirty = true;
                rulesState.Text = Loc.T("Есть несохранённые изменения.");
                title.Text = $"{index + 1}. {RuleTitle(rule)}";
            };
            // AcceptsReturn before Text: a single-line box keeps only the first line of what it is given,
            // and the next edit would save the rule without the rest.
            TextBox lines = new()
            {
                Header = Loc.T("Строки, по одной на строке"),
                AcceptsReturn = true,
                TextWrapping = TextWrapping.NoWrap,
                Height = 160,
                FontFamily = new FontFamily("Consolas"),
                PlaceholderText = Loc.T("Пусто. Добавьте строку ниже или впишите сюда."),
            };
            lines.Text = rule.Lines.Replace("\n", "\r");
            ScrollViewer.SetVerticalScrollBarVisibility(lines, ScrollBarVisibility.Auto);
            lines.TextChanged += (_, _) =>
            {
                rule.Lines = lines.Text.Replace("\r\n", "\n").Replace('\r', '\n');
                geoHint.Visibility = NeedsGeoHint(rule) ? Visibility.Visible : Visibility.Collapsed;
                rulesDirty = true;
                rulesState.Text = Loc.T("Есть несохранённые изменения.");
                title.Text = $"{index + 1}. {RuleTitle(rule)}";
            };
            body.Children.Add(name);
            body.Children.Add(lines);
            body.Children.Add(AddLineBox(rule, lines));
        }
        foreach (string error in rule.Errors)
        {
            body.Children.Add(new TextBlock
            {
                Text = error,
                TextWrapping = TextWrapping.Wrap,
                Foreground = (Brush)Application.Current.Resources["SystemFillColorCriticalBrush"],
            });
        }
        return Card(body);
    }

    /// The rule has `geoip:` lines and no line that matches a name (`suffix:`, `domain:`, `full:`,
    /// `keyword:`, `geosite:` or a bare name).
    private static bool NeedsGeoHint(RuleDraft rule)
    {
        List<string> entries = rule.Entries;
        static bool Kind(string line, string kind) => line.StartsWith(kind, StringComparison.OrdinalIgnoreCase);
        static bool IsName(string line)
        {
            int colon = line.IndexOf(':');
            if (colon > 0 && !System.Net.IPAddress.TryParse(line.Trim('[', ']'), out _) && !line.Contains('/'))
            {
                string kind = line[..colon].ToLowerInvariant();
                return kind is "suffix" or "domain" or "full" or "keyword" or "geosite";
            }
            string host = line.Split('/')[0].Trim('[', ']');
            return !System.Net.IPAddress.TryParse(host, out _) && colon < 0;
        }
        return entries.Any(line => Kind(line, "geoip:")) && !entries.Any(IsName);
    }

    private void Move(int index, int by)
    {
        int to = index + by;
        if (to < 0 || to >= rules.Count)
        {
            return;
        }
        (rules[index], rules[to]) = (rules[to], rules[index]);
        MarkRulesDirty();
    }

    private static ComboBox ActionBox(string current, Action<string> chosen)
    {
        ComboBox box = new() { MinWidth = 150 };
        foreach ((string tag, string text) in Actions)
        {
            box.Items.Add(new ComboBoxItem { Content = text, Tag = tag });
            if (tag == current)
            {
                box.SelectedIndex = box.Items.Count - 1;
            }
        }
        box.SelectionChanged += (_, _) =>
        {
            if ((box.SelectedItem as ComboBoxItem)?.Tag is string tag && tag != current)
            {
                chosen(tag);
            }
        };
        return box;
    }

    private static Border Card(UIElement child) => new()
    {
        Child = child,
        Padding = new Thickness(10, 6, 10, 6),
        CornerRadius = new CornerRadius(4),
        BorderThickness = new Thickness(1),
        BorderBrush = (Brush)Application.Current.Resources["CardStrokeColorDefaultBrush"],
        Background = (Brush)Application.Current.Resources["CardBackgroundFillColorDefaultBrush"],
    };
}
