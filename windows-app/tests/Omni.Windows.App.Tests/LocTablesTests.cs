using System.Text.RegularExpressions;
using Omni.Windows.App;
using Xunit;
using Xunit.Abstractions;

namespace Omni.Windows.App.Tests;

/// <summary>
/// The language tables (docs/decisions/languages.md) against the shell's sources: every translated key is
/// a Russian text the shell still shows (a removed text leaves no stale line), every translation keeps its
/// template's placeholders (a lost «{0}» would throw at the place that formats it), and the share
/// translated is printed.
/// </summary>
public sealed partial class LocTablesTests(ITestOutputHelper output)
{
    [Theory]
    [InlineData("en")]
    [InlineData("de")]
    public void Every_translation_has_a_source_and_keeps_its_placeholders(string code)
    {
        HashSet<string> sources = SourceKeys();
        Dictionary<string, string> table = Loc.LoadTable(code);

        string[] stale = table.Keys.Where(key => !sources.Contains(key)).ToArray();
        Assert.True(stale.Length == 0, $"{code}: keys with no source text: {string.Join(" | ", stale.Take(20))}");

        string[] broken = table
            .Where(pair => !Placeholders(pair.Key).SetEquals(Placeholders(pair.Value)))
            .Select(pair => pair.Key)
            .ToArray();
        Assert.True(broken.Length == 0, $"{code}: placeholders differ: {string.Join(" | ", broken.Take(20))}");

        output.WriteLine($"{code}: {table.Count} of {sources.Count} texts translated");
    }

    /// <summary>
    /// A Russian text in the shell's code goes through Loc.T / Loc.F, or it stays Russian in every
    /// language — and, since the language now switches on the fly, it is not built again either. Two
    /// such lines were found by the switch check (2026-12-14). Not counted: comments, the test channel
    /// (its commands match the Russian names on purpose), traces, and comparisons with text the core
    /// gives; a line marked «// as is».
    /// </summary>
    [Fact]
    public void Every_russian_text_in_code_goes_through_loc()
    {
        string app = ResolveAppPath();
        List<string> bare = [];
        foreach (string file in Directory.EnumerateFiles(app, "*.cs", SearchOption.AllDirectories))
        {
            string relative = Path.GetRelativePath(app, file);
            if (relative.StartsWith("bin", StringComparison.OrdinalIgnoreCase) ||
                relative.StartsWith("obj", StringComparison.OrdinalIgnoreCase) ||
                relative.Contains("TestChannel", StringComparison.Ordinal))
            {
                continue;
            }

            string[] lines = File.ReadAllLines(file);
            bool inTestMethod = false;
            for (int i = 0; i < lines.Length; i++)
            {
                string line = lines[i];
                string trimmed = line.TrimStart();
                // A method the test channel calls («…ForUiTest») matches Russian names on purpose.
                if (trimmed.Contains("ForUiTest(", StringComparison.Ordinal) && trimmed.StartsWith("internal", StringComparison.Ordinal))
                {
                    inTestMethod = true;
                }
                else if (inTestMethod && line.StartsWith("    }", StringComparison.Ordinal))
                {
                    inTestMethod = false;
                }

                // «// as is»: a text shown the same in every language, said so where it is.
                if (inTestMethod || trimmed.StartsWith("//", StringComparison.Ordinal) || trimmed.StartsWith("*", StringComparison.Ordinal) ||
                    line.Contains("// as is", StringComparison.Ordinal))
                {
                    continue;
                }

                foreach (Match literal in LiteralPattern().Matches(line))
                {
                    if (!CyrillicPattern().IsMatch(literal.Value))
                    {
                        continue;
                    }

                    string before = line[..literal.Index];
                    if (LocCallBefore().IsMatch(before) || ComparisonBefore().IsMatch(before) || TraceLine().IsMatch(line))
                    {
                        continue;
                    }

                    bare.Add($"{relative}:{i + 1}: {trimmed}");
                }
            }
        }

        Assert.True(bare.Count == 0, "Russian text outside Loc:" + Environment.NewLine + string.Join(Environment.NewLine, bare.Take(30)));
    }

    /// <summary>
    /// A translation made once into a static table keeps the language of the start: after a switch
    /// its texts stay in the old one (the error tables did, 2026-12-14). A table keeps Russian keys
    /// (Loc.N) and translates where it shows them.
    /// </summary>
    [Fact]
    public void No_translation_is_frozen_in_a_static_field()
    {
        string app = ResolveAppPath();
        List<string> frozen = [];
        foreach (string file in Directory.EnumerateFiles(app, "*.cs", SearchOption.AllDirectories))
        {
            string relative = Path.GetRelativePath(app, file);
            if (relative.StartsWith("bin", StringComparison.OrdinalIgnoreCase) ||
                relative.StartsWith("obj", StringComparison.OrdinalIgnoreCase))
            {
                continue;
            }

            string text = File.ReadAllText(file);
            foreach (Match field in StaticFieldPattern().Matches(text))
            {
                // A method with a default value («Build(bool x =») is not a field.
                if (Regex.IsMatch(field.Value, @"\w\(", RegexOptions.None))
                {
                    continue;
                }

                // The initializer: up to the «;» outside brackets.
                int depth = 0;
                int end = field.Index + field.Length;
                for (; end < text.Length; end++)
                {
                    char c = text[end];
                    if (c is '(' or '[' or '{') depth++;
                    else if (c is ')' or ']' or '}') depth--;
                    else if (c == ';' && depth <= 0) break;
                }

                string initializer = text[(field.Index + field.Length)..Math.Min(end, text.Length)];
                if (initializer.Contains("Loc.T(", StringComparison.Ordinal) || initializer.Contains("Loc.F(", StringComparison.Ordinal))
                {
                    int line = text[..field.Index].Count(c => c == '\n') + 1;
                    frozen.Add($"{relative}:{line}: {field.Value.Trim()}");
                }
            }
        }

        Assert.True(frozen.Count == 0, "translated once, in a static field:" + Environment.NewLine + string.Join(Environment.NewLine, frozen));
    }

    // A static field with an initializer (not a property «=>», not a const).
    [GeneratedRegex(@"\bstatic\s+(?:readonly\s+)?[\w<>\[\](),.? ]+?\s+\w+\s*=(?!>)")]
    private static partial Regex StaticFieldPattern();

    [GeneratedRegex(@"\$?@?""(?:[^""\\]|\\.)*""")]
    private static partial Regex LiteralPattern();

    // Cyrillic, or written as escapes («\u041d…» hid a whole settings page from the tables).
    [GeneratedRegex(@"[\u0400-\u04FF]|\\u04[0-4][0-9a-fA-F]")]
    private static partial Regex CyrillicPattern();

    [GeneratedRegex(@"Loc\.(?:[TFN]\(\s*|Item\(\s*|Put\([^,()]+,\s*""[^""]*"",\s*)$")]
    private static partial Regex LocCallBefore();

    [GeneratedRegex(@"(==|!=|StartsWith\(|EndsWith\(|Contains\(|Equals\(|case|or)\s*$")]
    private static partial Regex ComparisonBefore();

    [GeneratedRegex(@"AppTrace|Debug\.Write|RecordError")]
    private static partial Regex TraceLine();

    private static HashSet<string> Placeholders(string text) =>
        PlaceholderPattern().Matches(text.Replace("{{", string.Empty).Replace("}}", string.Empty))
            .Select(match => match.Value)
            .ToHashSet(StringComparer.Ordinal);

    private static HashSet<string> SourceKeys()
    {
        string app = ResolveAppPath();
        HashSet<string> keys = new(StringComparer.Ordinal);
        foreach (string file in Directory.EnumerateFiles(app, "*.*", SearchOption.AllDirectories))
        {
            string relative = Path.GetRelativePath(app, file);
            if (relative.StartsWith("bin", StringComparison.OrdinalIgnoreCase) ||
                relative.StartsWith("obj", StringComparison.OrdinalIgnoreCase))
            {
                continue;
            }

            if (file.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
            {
                foreach (Match match in CodeKeyPattern().Matches(File.ReadAllText(file)))
                {
                    keys.Add(Regex.Unescape(match.Groups[1].Value));
                }
            }
            else if (file.EndsWith(".xaml", StringComparison.OrdinalIgnoreCase))
            {
                foreach (Match match in XamlKeyPattern().Matches(File.ReadAllText(file)))
                {
                    string text = Regex.Replace(match.Groups[1].Value, @"\\(.)", "$1");
                    keys.Add(System.Net.WebUtility.HtmlDecode(text));
                }
            }
        }

        keys.UnionWith(CoreKeys());
        return keys;
    }

    /// <summary>
    /// The core's texts for people (`omni_types::ui_text("…", …)`, docs/decisions/languages.md,
    /// «Тексты ядра»): new, so each is translated from the start.
    /// </summary>
    [Theory]
    [InlineData("en")]
    [InlineData("de")]
    public void Every_core_text_is_translated(string code)
    {
        HashSet<string> core = CoreKeys();
        Assert.NotEmpty(core);
        Dictionary<string, string> table = Loc.LoadTable(code);
        string[] missing = core.Where(key => !table.ContainsKey(key)).Order(StringComparer.Ordinal).ToArray();
        Assert.True(missing.Length == 0, $"{code}: core texts not translated: {string.Join(" | ", missing)}");
    }

    private static HashSet<string> CoreKeys()
    {
        string crates = Path.GetFullPath(Path.Combine(ResolveAppPath(), "..", "..", "..", "core-rust", "crates"));
        HashSet<string> keys = new(StringComparer.Ordinal);
        foreach (string file in Directory.EnumerateFiles(crates, "*.rs", SearchOption.AllDirectories))
        {
            string name = Path.GetFileName(file);
            if (name.StartsWith("tests", StringComparison.Ordinal) || name == "ui_text.rs")
            {
                continue;
            }

            foreach (Match match in CoreKeyPattern().Matches(File.ReadAllText(file)))
            {
                keys.Add(Regex.Replace(match.Groups[1].Value, @"\\(.)", "$1"));
            }
        }

        return keys;
    }

    // ui_text("…", &[…]) — the template is the first argument.
    [GeneratedRegex(@"\bui_text\(\s*""((?:[^""\\]|\\.)*)""")]
    private static partial Regex CoreKeyPattern();

    private static string ResolveAppPath()
    {
        DirectoryInfo? current = new(AppContext.BaseDirectory);
        while (current is not null && !string.Equals(current.Name, "windows-app", StringComparison.OrdinalIgnoreCase))
        {
            current = current.Parent;
        }

        Assert.NotNull(current);
        return Path.Combine(current!.FullName, "src", "Omni.Windows.App");
    }

    // Loc.T("…") / Loc.F("…", …) / Loc.N("…") / Loc.Item("…", tag) / Loc.Put(target, "Property", "…").
    [GeneratedRegex(@"Loc\.(?:[TFN]\(\s*|Item\(\s*|Put\([^,()]+,\s*""[^""]*"",\s*)""((?:[^""\\]|\\.)*)""")]
    private static partial Regex CodeKeyPattern();

    [GeneratedRegex(@"\{l:Tr Text='((?:[^'\\]|\\.)*)'\}")]
    private static partial Regex XamlKeyPattern();

    [GeneratedRegex(@"\{\d+(,-?\d+)?(:[^{}]*)?\}")]
    private static partial Regex PlaceholderPattern();
}
