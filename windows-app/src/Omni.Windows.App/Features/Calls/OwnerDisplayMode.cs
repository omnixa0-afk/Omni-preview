using System.Runtime.InteropServices;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// Windows can replace a disconnected monitor with a small synthetic desktop.
/// Resize only that desktop, before WGC and pointer mapping sample its bounds.
internal sealed class OwnerDisplayMode : IDisposable
{
    private const uint Primary = 4, Attached = 1, Test = 2;
    internal readonly record struct Output(string Name, string Monitor, int Width, int Height);
    private readonly Func<Output?> read;
    private readonly Func<Output, uint, int> change;
    private readonly Output original;
    private readonly Output applied;
    private readonly string? notePath;
    private bool released;

    /// What we changed, kept on disk while the session holds it. A crash leaves the mode
    /// in place until the monitor returns or Windows restarts; the next start puts it back.
    /// `Boot` tells a note of this Windows session from one left before a restart: a restart
    /// already undid that change, and the same mode now may belong to another Omni copy.
    internal readonly record struct Note(Output Original, Output Applied, DateTimeOffset Boot);
    internal const string NoteFileName = "owner-display-mode.txt";
    private static readonly TimeSpan BootTolerance = TimeSpan.FromMinutes(5);

    internal static DateTimeOffset CurrentBoot() =>
        DateTimeOffset.UtcNow - TimeSpan.FromMilliseconds(Environment.TickCount64);

    private OwnerDisplayMode(Output original, Output applied, Func<Output?> read, Func<Output, uint, int> change,
        string? notePath)
    {
        this.original = original;
        this.applied = applied;
        this.read = read;
        this.change = change;
        this.notePath = notePath;
    }

    internal static bool IsFallback(int count, string id, int width, int height) =>
        count == 1 && width is > 0 and <= 1280 && height is > 0 and <= 1024 && width >= height &&
        width * 3 <= height * 4 &&
        (id.Length == 0 || id.StartsWith(@"MONITOR\Default_Monitor\", StringComparison.OrdinalIgnoreCase));

    internal static OwnerDisplayMode? TryAcquire(string appDirectory) =>
        TryAcquire(ReadSingle, Change, Path.Combine(appDirectory, NoteFileName));

    /// At start: a mode left by a session that never ended goes back, if it is still ours.
    internal static void RestoreAfterCrash(string appDirectory) =>
        RestoreAfterCrash(Path.Combine(appDirectory, NoteFileName), ReadSingle, Change, CurrentBoot());

    internal static void RestoreAfterCrash(string notePath, Func<Output?> read, Func<Output, uint, int> change,
        DateTimeOffset boot)
    {
        Note? note;
        try
        {
            if (!File.Exists(notePath)) return;
            note = ParseNote(File.ReadAllLines(notePath));
        }
        catch (Exception ex)
        {
            note = null;
            AppTrace.WriteFailure("remote-control/display", "read note", ex);
        }

        if (note is { } left && (left.Boot - boot).Duration() <= BootTolerance && read() == left.Applied)
        {
            int result = change(left.Original, 0);
            AppTrace.Write("remote-control/display",
                $"restore after crash {left.Original.Width}x{left.Original.Height}, result={result}");
            if (result != 0) return; // still ours: the next start tries again
        }
        DeleteNote(notePath);
    }

    internal static OwnerDisplayMode? TryAcquire(Func<Output?> read, Func<Output, uint, int> change,
        string? notePath = null)
    {
        if (read() is not { } current ||
            !IsFallback(1, current.Monitor, current.Width, current.Height))
        {
            return null;
        }

        foreach (var (w, h) in new[] { (1920, 1080), (1600, 900), (1280, 720) })
        {
            if (w <= current.Width || w * h <= current.Width * current.Height)
                continue;

            var target = current with { Width = w, Height = h };
            if (change(target, Test) != 0 || read() != current)
                continue;

            // The note goes first: a crash between the change and the note would leave nothing to restore by.
            if (notePath is not null && !WriteNote(notePath, new Note(current, target, CurrentBoot())))
                return null;

            int result = change(target, 0);
            AppTrace.Write("remote-control/display", $"fallback {current.Width}x{current.Height} -> {w}x{h}, result={result}");
            if (result == 0)
                return new OwnerDisplayMode(current, target, read, change, notePath);
            if (notePath is not null) DeleteNote(notePath);
        }
        return null;
    }

    public void Dispose()
    {
        if (released) return;
        released = true;
        // A reconnected monitor or a mode chosen by the owner takes precedence.
        if (read() == applied)
        {
            int result = change(original, 0);
            AppTrace.Write("remote-control/display", $"restore {original.Width}x{original.Height}, result={result}");
            if (result != 0) return; // the note stays: the next start tries again
        }
        if (notePath is not null) DeleteNote(notePath);
    }

    // One field per line: device and monitor ids never hold a line break. No JSON: the trimmed
    // build has reflection-based serialization off.
    internal static string[] FormatNote(Note note) =>
    [
        note.Original.Name, note.Original.Monitor,
        $"{note.Original.Width}", $"{note.Original.Height}", $"{note.Applied.Width}", $"{note.Applied.Height}",
        $"{note.Boot.ToUnixTimeSeconds()}",
    ];

    internal static Note? ParseNote(string[] lines)
    {
        if (lines.Length != 7 ||
            !int.TryParse(lines[2], out int ow) || !int.TryParse(lines[3], out int oh) ||
            !int.TryParse(lines[4], out int aw) || !int.TryParse(lines[5], out int ah) ||
            !long.TryParse(lines[6], out long boot) || ow <= 0 || oh <= 0 || aw <= 0 || ah <= 0)
        {
            return null;
        }
        var original = new Output(lines[0], lines[1], ow, oh);
        return new Note(original, original with { Width = aw, Height = ah }, DateTimeOffset.FromUnixTimeSeconds(boot));
    }

    private static bool WriteNote(string path, Note note)
    {
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            File.WriteAllLines(path, FormatNote(note));
            return true;
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("remote-control/display", "write note", ex);
            return false;
        }
    }

    private static void DeleteNote(string path)
    {
        try { File.Delete(path); }
        catch (Exception ex) { AppTrace.WriteFailure("remote-control/display", "delete note", ex); }
    }

    internal static Output? ReadSingle()
    {
        if (ScreenShareCaptureSource.VirtualDesktop().Monitors != 1) return null;
        for (uint i = 0; ; i++)
        {
            Device adapter = new();
            if (!EnumDisplayDevicesW(null, i, ref adapter, 0)) return null;
            if ((adapter.Flags & (Attached | Primary)) != (Attached | Primary)) continue;
            Mode mode = new();
            if (!EnumDisplaySettingsW(adapter.Name, -1, ref mode)) return null;
            string id = "";
            for (uint j = 0; ; j++)
            {
                Device monitor = new();
                if (!EnumDisplayDevicesW(adapter.Name, j, ref monitor, 0)) break;
                if ((monitor.Flags & Attached) == 0) continue;
                if (id.Length != 0 || string.IsNullOrEmpty(monitor.Id)) return null;
                id = monitor.Id;
            }
            return new Output(adapter.Name, id, mode.Width, mode.Height);
        }
    }

    private static int Change(Output output, uint flags)
    {
        // DM_PELSWIDTH | DM_PELSHEIGHT only. Never persist to the registry.
        Mode mode = new() { Fields = 0x180000, Width = output.Width, Height = output.Height };
        return ChangeDisplaySettingsExW(output.Name, ref mode, 0, flags, 0);
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct Device
    {
        public int Size = Marshal.SizeOf<Device>();
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string Name = "";
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Description = "";
        public uint Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Id = "";
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string Key = "";
        public Device() { }
    }

    // DEVMODEW (display variant), unused fields left at zero.
    [StructLayout(LayoutKind.Explicit, Size = 220)]
    private struct Mode
    {
        [FieldOffset(68)] public ushort Size = 220;
        [FieldOffset(72)] public uint Fields;
        [FieldOffset(172)] public int Width;
        [FieldOffset(176)] public int Height;
        public Mode() { }
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern bool EnumDisplayDevicesW(string? device, uint index, ref Device info, uint flags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern bool EnumDisplaySettingsW(string device, int index, ref Mode mode);
    [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
    private static extern int ChangeDisplaySettingsExW(string device, ref Mode mode, nint hwnd, uint flags, nint parameter);
}
