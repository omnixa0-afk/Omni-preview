using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class DevicePreferencesFileTests : IDisposable
{
    private readonly string folder = Directory.CreateTempSubdirectory("omni-prefs-").FullName;

    private string FilePath => Path.Combine(folder, "device-preferences.json");

    public void Dispose() => Directory.Delete(folder, recursive: true);

    [Fact]
    public void One_choice_changes_and_the_others_stay()
    {
        DevicePreferencesFile.Change(FilePath, document => document["theme"] = "dark");
        DevicePreferencesFile.Change(FilePath, document => document["listWidth"] = 300);
        Assert.Equal("dark", DevicePreferencesFile.Read(FilePath)["theme"]?.GetValue<string>());
        Assert.Single(Directory.GetFiles(folder));
    }

    [Fact]
    public void A_file_that_cannot_be_read_is_not_written_over()
    {
        DevicePreferencesFile.Change(FilePath, document => document["theme"] = "dark");
        using (new FileStream(FilePath, FileMode.Open, FileAccess.Read, FileShare.None))
        {
            Assert.ThrowsAny<IOException>(() => DevicePreferencesFile.Change(FilePath, document => document["listWidth"] = 300));
        }

        Assert.Equal("dark", DevicePreferencesFile.Read(FilePath)["theme"]?.GetValue<string>());
    }

    [Fact]
    public void A_file_cut_in_the_middle_starts_anew()
    {
        File.WriteAllText(FilePath, "{\"theme\":\"da");
        DevicePreferencesFile.Change(FilePath, document => document["theme"] = "light");
        Assert.Equal("light", DevicePreferencesFile.Read(FilePath)["theme"]?.GetValue<string>());
    }
}
