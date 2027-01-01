using System.Diagnostics;
using System.Text.Json.Serialization;

namespace Omni.Windows.App.Core;

/// <summary>A newer release the core found and whose signature it checked.</summary>
internal sealed record UpdateOffer(
    [property: JsonPropertyName("version")] string Version,
    [property: JsonPropertyName("notes")] string Notes,
    [property: JsonPropertyName("size")] long Size);

/// <summary>
/// The program's own file on an update (docs/decisions/updates-from-github.md). Windows lets a running
/// exe be renamed, not written: the old one steps aside and the new one takes its name, so there is a
/// working Omni.exe after any interruption. What already runs from it goes on from its unpacked files.
/// </summary>
internal static class AppUpdate
{
    internal const string ReleasesPage = "https://github.com/omnixa0-afk/Omni-preview/releases";

    /// <summary>`--after-update &lt;pid&gt;`: the process that put us in place, to be waited for.</summary>
    internal const string AfterUpdateArgument = "--after-update";

    /// <summary>Come up by the clock, not as a window over somebody's work.</summary>
    internal const string HiddenArgument = "--hidden";

    private const int PreviousProcessWaitMs = 40_000;

    internal static string NewFile(string exe) => exe + ".new";

    internal static string OldFile(string exe) => exe + ".old";

    /// <summary>The one-file program this process runs from; null in a developer's build of many files.</summary>
    internal static string? OwnFile { get; } =
        string.Equals(
            Path.TrimEndingDirectorySeparator(AppContext.BaseDirectory),
            Path.GetDirectoryName(Environment.ProcessPath),
            StringComparison.OrdinalIgnoreCase)
            ? null // its assemblies lie beside the exe: not unpacked from it
            : Environment.ProcessPath;

    /// <summary>This build's version as the releases name it, without `+commit`.</summary>
    internal static string CurrentVersion { get; } =
        (System.Reflection.CustomAttributeExtensions.GetCustomAttribute<System.Reflection.AssemblyInformationalVersionAttribute>(typeof(AppUpdate).Assembly)
            ?.InformationalVersion ?? string.Empty).Split('+')[0];

    /// <summary>Whether <paramref name="one"/> is a newer release than <paramref name="other"/>; the core orders them the same.</summary>
    internal static bool IsNewer(string? one, string? other)
    {
        if (Parse(one) is not { } a || Parse(other) is not { } b)
        {
            return false;
        }

        int numbers = a.Numbers.CompareTo(b.Numbers);
        return numbers > 0
            || (numbers == 0 && b.Suffix.Length > 0 && (a.Suffix.Length == 0 || string.CompareOrdinal(a.Suffix, b.Suffix) > 0));
    }

    private static (Version Numbers, string Suffix)? Parse(string? text)
    {
        string[] parts = (text ?? string.Empty).Split('+')[0].Split('-', 2);
        return Version.TryParse(parts[0], out Version? numbers) ? (numbers, parts.Length > 1 ? parts[1] : string.Empty) : null;
    }

    /// <summary>Whether the exe at <paramref name="path"/> is a newer release than the one at <paramref name="than"/>.</summary>
    internal static bool IsNewerFile(string path, string than)
        => IsNewer(FileVersionInfo.GetVersionInfo(path).ProductVersion, FileVersionInfo.GetVersionInfo(than).ProductVersion);

    /// <summary>A program in a folder closed to its user (`Program Files`) cannot replace itself.</summary>
    internal static bool CanReplace(string exe)
    {
        string probe = exe + ".probe";
        try
        {
            using FileStream file = new(probe, FileMode.Create, FileAccess.Write, FileShare.None, 1, FileOptions.DeleteOnClose);
            return true;
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            return false;
        }
    }

    /// <summary>The new file takes the program's name. Throws with the program's file as it was.</summary>
    internal static void Swap(string exe)
    {
        File.Delete(OldFile(exe));
        File.Move(exe, OldFile(exe));
        try
        {
            File.Move(NewFile(exe), exe);
        }
        catch
        {
            File.Move(OldFile(exe), exe);
            throw;
        }
    }

    /// <summary>The new file would not start: the old one gets its name back.</summary>
    internal static void SwapBack(string exe)
    {
        File.Delete(exe);
        File.Move(OldFile(exe), exe);
    }

    /// <summary>What is left beside the program: the version before this one, a file never installed.</summary>
    internal static void RemoveLeftovers(string exe, bool downloaded)
    {
        string[] files = downloaded ? [OldFile(exe), NewFile(exe), NewFile(exe) + ".part"] : [OldFile(exe)];
        foreach (string file in files)
        {
            try
            {
                File.Delete(file);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                AppTrace.Write("app/update", $"kept {Path.GetFileName(file)}: {ex.Message}");
            }
        }
    }

    /// <summary>This launch's arguments for the version that takes over, without what was meant for us alone.</summary>
    internal static List<string> ArgumentsForNext(IReadOnlyList<string> current, int processId, bool hidden)
    {
        List<string> next = [];
        for (int i = 0; i < current.Count; i++)
        {
            if (current[i] == AfterUpdateArgument)
            {
                i++;
            }
            else if (current[i] != HiddenArgument)
            {
                next.Add(current[i]);
            }
        }

        next.Add(AfterUpdateArgument);
        next.Add(processId.ToString(System.Globalization.CultureInfo.InvariantCulture));
        if (hidden)
        {
            next.Add(HiddenArgument);
        }

        return next;
    }

    /// <summary>The version before us holds the profile and its window until it is gone.</summary>
    internal static void WaitForPrevious(IReadOnlyList<string> args)
    {
        int at = -1;
        for (int i = 0; i < args.Count; i++)
        {
            at = args[i] == AfterUpdateArgument ? i : at;
        }

        if (at < 0 || at + 1 >= args.Count || !int.TryParse(args[at + 1], out int processId))
        {
            return;
        }

        try
        {
            using Process previous = Process.GetProcessById(processId);
            previous.WaitForExit(PreviousProcessWaitMs);
        }
        catch (Exception ex) when (ex is ArgumentException or InvalidOperationException or System.ComponentModel.Win32Exception)
        {
            // Gone already.
        }
    }
}
