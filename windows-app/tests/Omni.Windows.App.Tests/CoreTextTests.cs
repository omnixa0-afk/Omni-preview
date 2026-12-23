using Omni.Windows.App;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The core's texts kept as template + values (`omni_types::ui_text`), read by the shell.
public sealed class CoreTextTests
{
    private static string Encoded(params string[] parts) =>
        Loc.CoreMark + System.Text.Json.JsonSerializer.Serialize(parts);

    [Fact]
    public void A_core_text_puts_its_values_into_its_template_and_reads_a_nested_one_too()
    {
        Assert.Equal("Алиса в группе", Loc.Core(Encoded("{0} в группе", "Алиса")));
        Assert.Equal("Вы: Фото", Loc.Core(Encoded("Вы: {0}", Encoded("Фото"))));
        Assert.Equal("Bob: {0}", Loc.Core(Encoded("{0}: {1}", "Bob", "{0}")));
    }

    [Fact]
    public void Finished_text_comes_back_as_it_is_and_a_broken_one_loses_only_the_mark()
    {
        Assert.Equal("просто текст", Loc.Core("просто текст"));
        Assert.Equal(string.Empty, Loc.Core(null));
        Assert.Equal("[не json", Loc.Core(Loc.CoreMark + "[не json"));
    }
}
