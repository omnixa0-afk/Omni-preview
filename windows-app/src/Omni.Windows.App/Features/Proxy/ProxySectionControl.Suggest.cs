using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Proxy;

// «Добавить строку» of a rule (docs/decisions/proxy-full.md «Редактор»): what to type next. With no
// kind typed — the kinds, each with what it matches, and the destinations seen lately; after a kind —
// its values: running programs after `process:`, list codes after `geoip:` / `geosite:`, and so on.
// A suggestion that is a whole line adds it; a kind only fills the box.
public sealed partial class ProxySectionControl
{
    private sealed record Suggestion(string Line, string Text, bool Whole)
    {
        public override string ToString() => Text;
    }

    private static (string Kind, string Text)[] Kinds =>
    new (string Kind, string Text)[]
    {
        ("suffix:", Loc.T("имя и всё под ним — suffix:example.com")),
        ("domain:", Loc.T("ровно это имя — domain:files.example.com")),
        ("keyword:", Loc.T("имя, где есть это слово — keyword:video")),
        ("geosite:", Loc.T("готовый список сайтов — geosite:youtube")),
        ("geoip:", Loc.T("адреса страны или сервиса — geoip:ru")),
        ("ip:", Loc.T("адрес или сеть — ip:203.0.113.0/24")),
        ("process:", Loc.T("программа — process:chrome.exe")),
        ("port:", Loc.T("порт или диапазон — port:443, port:5000-6000")),
        ("network:", Loc.T("только TCP или только UDP")),
    };

    private static (string Code, string Text)[] GeoSites =>
    new (string Code, string Text)[]
    {
        ("category-ads-all", Loc.T("реклама и счётчики")),
        ("category-ru", Loc.T("российские сайты")),
        ("google", "Google"),
        ("youtube", "YouTube"),
        ("telegram", "Telegram"),
        ("whatsapp", "WhatsApp"),
        ("discord", "Discord"),
        ("instagram", "Instagram"),
        ("facebook", "Facebook"),
        ("twitter", "X (Twitter)"),
        ("tiktok", "TikTok"),
        ("netflix", "Netflix"),
        ("spotify", "Spotify"),
        ("github", "GitHub"),
        ("microsoft", "Microsoft"),
        ("apple", "Apple"),
        ("steam", "Steam"),
    };

    private static (string Code, string Text)[] GeoIps =>
    new (string Code, string Text)[]
    {
        ("private", Loc.T("локальные сети")),
        ("ru", Loc.T("Россия")),
        ("by", Loc.T("Беларусь")),
        ("kz", Loc.T("Казахстан")),
        ("ua", Loc.T("Украина")),
        ("cn", Loc.T("Китай")),
        ("us", Loc.T("США")),
        ("telegram", Loc.T("адреса Telegram")),
        ("google", Loc.T("адреса Google")),
        ("cloudflare", Loc.T("адреса Cloudflare")),
        ("netflix", Loc.T("адреса Netflix")),
    };

    private static (string Value, string Text)[] Ports =>
    new (string Value, string Text)[]
    {
        ("443", Loc.T("HTTPS и QUIC")),
        ("80", "HTTP"),
        ("53", "DNS"),
        ("3478", Loc.T("STUN (звонки)")),
        ("22", "SSH"),
    };

    private List<ProxyRecentRecord> recent = new();
    private List<string> runningPrograms = new();
    private DateTime programsReadAt = DateTime.MinValue;

    /// Re-read the destinations seen lately (the core keeps the last 200 in memory).
    private async Task LoadRecentAsync()
    {
        if (bridge is not { IsInitialized: true })
        {
            return;
        }
        try
        {
            RustBridge b = bridge;
            recent = await Task.Run(b.GetProxyRecent);
        }
        catch (Exception ex)
        {
            AppTrace.Write("proxy/recent", $"read failed: {ex.Message}");
        }
    }

    /// The programs running now, by file name (read at most every 10 s, off the UI thread).
    private async Task LoadRunningProgramsAsync()
    {
        if (DateTime.UtcNow - programsReadAt < TimeSpan.FromSeconds(10))
        {
            return;
        }
        programsReadAt = DateTime.UtcNow;
        runningPrograms = await Task.Run(() =>
        {
            List<string> names = new();
            foreach (Process process in Process.GetProcesses())
            {
                using (process)
                {
                    if (process.Id > 4 && !string.IsNullOrEmpty(process.ProcessName))
                    {
                        names.Add(process.ProcessName + ".exe");
                    }
                }
            }
            return names.Distinct(StringComparer.OrdinalIgnoreCase).OrderBy(name => name, StringComparer.OrdinalIgnoreCase).ToList();
        });
    }

    /// The box under a rule's lines: suggests, and adds the chosen or typed line to `rule`.
    private AutoSuggestBox AddLineBox(RuleDraft rule, TextBox lines)
    {
        AutoSuggestBox box = new()
        {
            PlaceholderText = Loc.T("Добавить строку: начните с suffix:, process:, geoip:…"),
            Width = 460,
            HorizontalAlignment = HorizontalAlignment.Left,
            UpdateTextOnSelect = false,
            QueryIcon = new SymbolIcon(Symbol.Add),
        };
        AutomationProperties_SetId(box, "ProxyRuleAddLine");
        void Show()
        {
            List<Suggestion> found = Suggest(box.Text);
            box.ItemsSource = found;
            box.IsSuggestionListOpen = found.Count > 0;
        }
        box.GotFocus += async (_, _) =>
        {
            await LoadRecentAsync();
            if (box.Text.StartsWith("process:", StringComparison.OrdinalIgnoreCase))
            {
                await LoadRunningProgramsAsync();
            }
            Show();
        };
        box.TextChanged += async (_, args) =>
        {
            if (args.Reason != AutoSuggestionBoxTextChangeReason.UserInput)
            {
                return;
            }
            if (box.Text.StartsWith("process:", StringComparison.OrdinalIgnoreCase))
            {
                await LoadRunningProgramsAsync();
            }
            Show();
        };
        void Add(string line)
        {
            line = line.Trim();
            if (line.Length == 0)
            {
                return;
            }
            string text = lines.Text.TrimEnd('\r', '\n');
            lines.Text = text.Length == 0 ? line : text + "\r" + line;
            box.Text = string.Empty;
            box.IsSuggestionListOpen = false;
        }
        box.SuggestionChosen += async (_, args) =>
        {
            if (args.SelectedItem is not Suggestion chosen)
            {
                return;
            }
            if (chosen.Whole)
            {
                Add(chosen.Line);
            }
            else
            {
                box.Text = chosen.Line;
                if (chosen.Line.Equals("process:", StringComparison.OrdinalIgnoreCase))
                {
                    await LoadRunningProgramsAsync();
                }
                Show();
            }
        };
        box.QuerySubmitted += (_, args) =>
        {
            if (args.ChosenSuggestion is null)
            {
                Add(args.QueryText);
            }
        };
        return box;
    }

    /// What to suggest for `typed`: at most 12 lines.
    private List<Suggestion> Suggest(string typed)
    {
        const int Most = 12;
        string text = typed.Trim();
        int colon = text.IndexOf(':');
        List<Suggestion> found = new();
        if (colon < 0)
        {
            found.AddRange(Kinds
                .Where(kind => kind.Kind.StartsWith(text, StringComparison.OrdinalIgnoreCase))
                .Select(kind => new Suggestion(kind.Kind, $"{kind.Kind}  {kind.Text}", Whole: false)));
            if (text.Length > 0)
            {
                foreach (string host in RecentHosts().Where(host => host.Contains(text, StringComparison.OrdinalIgnoreCase)))
                {
                    found.Add(new Suggestion(host, Loc.F("{0}  — недавно", host), Whole: true));
                    if (ParentName(host) is string parent)
                    {
                        found.Add(new Suggestion("suffix:" + parent, Loc.F("suffix:{0}  — {1} и всё под ним", parent, parent), Whole: true));
                    }
                }
            }
            return found.DistinctBy(s => s.Line).Take(Most).ToList();
        }
        string kind = text[..(colon + 1)].ToLowerInvariant();
        string value = text[(colon + 1)..].Trim();
        bool Fits(string candidate) => candidate.Contains(value, StringComparison.OrdinalIgnoreCase);
        // Matches from the start of the name first.
        bool Starts(string candidate) => candidate.StartsWith(value, StringComparison.OrdinalIgnoreCase);
        switch (kind)
        {
            case "process:":
                IEnumerable<string> programs = recent
                    .Select(seen => seen.Program)
                    .OfType<string>()
                    .Concat(runningPrograms)
                    .Distinct(StringComparer.OrdinalIgnoreCase);
                found.AddRange(programs.Where(Fits).OrderBy(program => Starts(program) ? 0 : 1).Select(program => new Suggestion("process:" + program, "process:" + program, Whole: true)));
                break;
            case "geosite:":
                found.AddRange(GeoSites.Where(site => Fits(site.Code) || Fits(site.Text))
                    .Select(site => new Suggestion("geosite:" + site.Code, $"geosite:{site.Code}  — {site.Text}", Whole: true)));
                break;
            case "geoip:":
                found.AddRange(GeoIps.Where(ip => Fits(ip.Code) || Fits(ip.Text))
                    .Select(ip => new Suggestion("geoip:" + ip.Code, $"geoip:{ip.Code}  — {ip.Text}", Whole: true)));
                break;
            case "port:":
                IEnumerable<(string Value, string Text)> ports = Ports.Concat(recent
                    .Select(seen => (seen.Port.ToString(System.Globalization.CultureInfo.InvariantCulture), Loc.T("недавно"))));
                found.AddRange(ports.Where(port => port.Value.StartsWith(value, StringComparison.Ordinal))
                    .DistinctBy(port => port.Value)
                    .Select(port => new Suggestion("port:" + port.Value, $"port:{port.Value}  — {port.Text}", Whole: true)));
                break;
            case "network:":
                found.Add(new Suggestion("network:tcp", Loc.T("network:tcp  — обычные соединения"), Whole: true));
                found.Add(new Suggestion("network:udp", Loc.T("network:udp  — QUIC, звонки, игры, DNS"), Whole: true));
                found.RemoveAll(s => !Fits(s.Line[(colon + 1)..]));
                break;
            case "ip:":
            case "cidr:":
                found.AddRange(recent.Select(seen => seen.Host).Where(IsAddress).Distinct().Where(Fits)
                    .Select(host => new Suggestion(kind + host, Loc.F("{0}{1}  — недавно", kind, host), Whole: true)));
                break;
            default:
                found.AddRange(RecentHosts().Where(Fits)
                    .Select(host => new Suggestion(kind + host, Loc.F("{0}{1}  — недавно", kind, host), Whole: true)));
                break;
        }
        return found.Take(Most).ToList();
    }

    /// Names seen lately, newest first (addresses left out).
    private IEnumerable<string> RecentHosts()
        => recent.Select(seen => seen.Host).Where(host => !IsAddress(host)).Distinct(StringComparer.OrdinalIgnoreCase);

    private static bool IsAddress(string host) => System.Net.IPAddress.TryParse(host.Trim('[', ']'), out _);

    /// `video.example.com` → `example.com`; a name of two labels or fewer has none.
    private static string? ParentName(string host)
    {
        string[] labels = host.Split('.');
        return labels.Length > 2 ? string.Join('.', labels[^2..]) : null;
    }
}
