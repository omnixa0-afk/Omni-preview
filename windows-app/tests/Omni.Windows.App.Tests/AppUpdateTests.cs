using Omni.Windows.App.Core;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class AppUpdateTests : IDisposable
{
    private readonly string folder = Directory.CreateTempSubdirectory("omni-update-").FullName;

    private string Exe => Path.Combine(folder, "Omni.exe");

    public void Dispose() => Directory.Delete(folder, recursive: true);

    [Theory]
    [InlineData("0.3.2-alpha", "0.3.1-alpha", true)]
    [InlineData("0.3.1", "0.3.1-alpha", true)]
    [InlineData("0.10.0", "0.9.9", true)]
    [InlineData("0.3.1-beta+abc", "0.3.1-alpha+def", true)]
    [InlineData("0.3.1-alpha", "0.3.1", false)]
    [InlineData("0.3.1-alpha+abc", "0.3.1-alpha+def", false)]
    [InlineData(null, "0.3.1", false)]
    [InlineData("0.3.2", "dev", false)]
    public void Releases_are_ordered_as_the_core_orders_them(string? one, string? other, bool newer)
        => Assert.Equal(newer, AppUpdate.IsNewer(one, other));

    [Fact]
    public void The_new_file_takes_the_name_and_the_old_one_stays_beside()
    {
        File.WriteAllText(Exe, "one");
        File.WriteAllText(AppUpdate.NewFile(Exe), "two");
        File.WriteAllText(AppUpdate.OldFile(Exe), "zero");

        AppUpdate.Swap(Exe);

        Assert.Equal("two", File.ReadAllText(Exe));
        Assert.Equal("one", File.ReadAllText(AppUpdate.OldFile(Exe)));
        AppUpdate.SwapBack(Exe);
        Assert.Equal("one", File.ReadAllText(Exe));
        Assert.False(File.Exists(AppUpdate.OldFile(Exe)));
    }

    [Fact]
    public void A_swap_that_fails_halfway_leaves_the_program_in_place()
    {
        File.WriteAllText(Exe, "one");
        File.WriteAllText(AppUpdate.NewFile(Exe), "two");
        using (File.Open(AppUpdate.NewFile(Exe), FileMode.Open, FileAccess.Read, FileShare.Read)) // an antivirus at it
        {
            Assert.ThrowsAny<IOException>(() => AppUpdate.Swap(Exe));
        }

        Assert.Equal("one", File.ReadAllText(Exe));
    }

    [Fact]
    public void The_next_version_gets_this_launchs_arguments_and_waits_for_us_alone()
        => Assert.Equal(
            ["--app-dir", "D:\\data", "--after-update", "20", "--hidden"],
            AppUpdate.ArgumentsForNext(["--app-dir", "D:\\data", "--after-update", "10", "--hidden"], 20, hidden: true));

    [Fact]
    public void The_folder_is_left_clean_after_asking_whether_it_can_be_written()
    {
        Assert.True(AppUpdate.CanReplace(Exe));
        Assert.Empty(Directory.GetFiles(folder));
        Assert.False(AppUpdate.CanReplace(Path.Combine(folder, "missing", "Omni.exe")));
    }
}
