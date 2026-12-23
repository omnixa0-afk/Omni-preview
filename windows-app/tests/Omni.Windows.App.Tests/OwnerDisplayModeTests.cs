using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class OwnerDisplayModeTests
{
    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void Restore_only_our_own_mode(bool reconnected)
    {
        var original = new OwnerDisplayMode.Output("display", "", 1024, 768);
        var current = original;
        int applies = 0;
        int Change(OwnerDisplayMode.Output output, uint flags)
        {
            if (flags == 2) return output.Width == 1920 ? -2 : 0;
            Assert.Equal(0u, flags);
            current = output;
            applies++;
            return 0;
        }

        var session = OwnerDisplayMode.TryAcquire(() => current, Change);
        Assert.NotNull(session);
        Assert.Equal((1600, 900), (current.Width, current.Height));
        var plugged = current with { Monitor = "physical" };
        if (reconnected) current = plugged;
        session.Dispose();
        session.Dispose();
        Assert.Equal(reconnected ? plugged : original, current);
        Assert.Equal(reconnected ? 1 : 2, applies);
    }

    [Fact]
    public void Unsupported_modes_are_only_probed()
    {
        var original = new OwnerDisplayMode.Output("display", "", 1024, 768);
        Assert.Null(OwnerDisplayMode.TryAcquire(() => original, (_, flags) =>
        {
            Assert.Equal(2u, flags);
            return -2;
        }));
    }

    [Fact]
    public void Read_windows_display_without_changing_it()
    {
        if (OwnerDisplayMode.ReadSingle() is { } display)
        {
            Assert.NotEmpty(display.Name);
            Assert.True(display.Width > 0 && display.Height > 0);
        }
    }

    [Theory]
    [InlineData(1, "", 1024, 768, true)]
    [InlineData(1, @"MONITOR\Default_Monitor\0001", 800, 600, true)]
    [InlineData(1, @"MONITOR\ACR032F\0001", 1024, 768, false)]
    [InlineData(1, "", 1920, 1080, false)]
    [InlineData(1, "", 768, 1024, false)]
    [InlineData(1, "", 1280, 720, false)]
    [InlineData(2, "", 1024, 768, false)]
    [InlineData(0, "", 0, 0, false)]
    public void Only_small_single_fallback_desktops_can_change(int count, string id, int w, int h, bool expected)
    {
        Assert.Equal(expected, OwnerDisplayMode.IsFallback(count, id, w, h));
    }

    [Fact]
    public void The_note_lives_exactly_as_long_as_the_changed_mode()
    {
        string dir = Directory.CreateTempSubdirectory("omni-display-").FullName;
        try
        {
            string note = Path.Combine(dir, OwnerDisplayMode.NoteFileName);
            var current = new OwnerDisplayMode.Output(@"\\.\DISPLAY1", "", 1024, 768);
            bool noteSeenBeforeChange = false;
            int Change(OwnerDisplayMode.Output output, uint flags)
            {
                if (flags == 0 && output.Width == 1920) noteSeenBeforeChange = File.Exists(note);
                if (flags == 0) current = output;
                return 0;
            }

            var session = OwnerDisplayMode.TryAcquire(() => current, Change, note);
            Assert.NotNull(session);
            Assert.True(noteSeenBeforeChange);
            session.Dispose();
            Assert.False(File.Exists(note));
            Assert.Equal(1024, current.Width);
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    [Fact]
    public void A_refused_change_leaves_no_note()
    {
        string dir = Directory.CreateTempSubdirectory("omni-display-").FullName;
        try
        {
            string note = Path.Combine(dir, OwnerDisplayMode.NoteFileName);
            var current = new OwnerDisplayMode.Output("display", "", 1024, 768);
            Assert.Null(OwnerDisplayMode.TryAcquire(() => current, (_, flags) => flags == 2 ? 0 : -1, note));
            Assert.False(File.Exists(note));
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    [Theory]
    [InlineData(true, false, true)]
    [InlineData(false, false, false)]
    [InlineData(true, true, false)]
    public void After_a_crash_only_our_own_mode_of_this_boot_goes_back(bool stillOurs, bool rebooted, bool restored)
    {
        string dir = Directory.CreateTempSubdirectory("omni-display-").FullName;
        try
        {
            string note = Path.Combine(dir, OwnerDisplayMode.NoteFileName);
            var original = new OwnerDisplayMode.Output(@"\\.\DISPLAY1", @"MONITOR\Default_Monitor\0001", 1024, 768);
            var applied = original with { Width = 1920, Height = 1080 };
            var boot = DateTimeOffset.FromUnixTimeSeconds(1_700_000_000);
            File.WriteAllLines(note, OwnerDisplayMode.FormatNote(new OwnerDisplayMode.Note(original, applied, boot)));
            var current = stillOurs ? applied : applied with { Monitor = "physical" };
            var changes = new List<OwnerDisplayMode.Output>();

            OwnerDisplayMode.RestoreAfterCrash(note, () => current, (output, flags) =>
            {
                Assert.Equal(0u, flags);
                changes.Add(output);
                return 0;
            }, rebooted ? boot.AddHours(3) : boot.AddSeconds(1));

            Assert.Equal(restored ? new[] { original } : Array.Empty<OwnerDisplayMode.Output>(), changes);
            Assert.False(File.Exists(note));
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    [Fact]
    public void A_damaged_note_changes_nothing_and_is_removed()
    {
        string dir = Directory.CreateTempSubdirectory("omni-display-").FullName;
        try
        {
            string note = Path.Combine(dir, OwnerDisplayMode.NoteFileName);
            File.WriteAllText(note, "garbage");
            OwnerDisplayMode.RestoreAfterCrash(note, () => null, (_, _) => throw new InvalidOperationException(),
                DateTimeOffset.UtcNow);
            Assert.False(File.Exists(note));
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    [Fact]
    public void A_failed_restore_keeps_the_note_for_the_next_start()
    {
        string dir = Directory.CreateTempSubdirectory("omni-display-").FullName;
        try
        {
            string note = Path.Combine(dir, OwnerDisplayMode.NoteFileName);
            var current = new OwnerDisplayMode.Output("display", "", 1024, 768);
            bool refuse = false;
            var session = OwnerDisplayMode.TryAcquire(() => current, (output, flags) =>
            {
                if (flags != 0) return 0;
                if (refuse) return -1;
                current = output;
                return 0;
            }, note);
            Assert.NotNull(session);
            refuse = true;
            session.Dispose();
            Assert.True(File.Exists(note));

            var left = OwnerDisplayMode.ParseNote(File.ReadAllLines(note));
            Assert.Equal(new OwnerDisplayMode.Output("display", "", 1024, 768), left?.Original);
            OwnerDisplayMode.RestoreAfterCrash(note, () => current, (_, _) => -1, OwnerDisplayMode.CurrentBoot());
            Assert.True(File.Exists(note));
            OwnerDisplayMode.RestoreAfterCrash(note, () => current, (output, _) => { current = output; return 0; },
                OwnerDisplayMode.CurrentBoot());
            Assert.False(File.Exists(note));
            Assert.Equal(1024, current.Width);
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }
}
