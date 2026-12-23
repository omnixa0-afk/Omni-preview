using Omni.Windows.App;
using Omni.Windows.App.Core;
using Xunit;

namespace Omni.Windows.App.Tests;

/// Limited and full remote access (docs/decisions/remote-control-v2.md §1), as the shell says them.
public sealed class RemoteAccessLevelTests
{
    [Fact]
    public void Each_level_says_what_it_lets_the_contact_do()
    {
        Assert.Contains("без Omni", MainWindow.BuildRemoteAccessLevelHint(full: false));
        Assert.Contains("окна администратора", MainWindow.BuildRemoteAccessLevelHint(full: true));
    }

    [Fact]
    public void The_cores_refusal_under_limited_control_is_said_in_the_users_words_for_any_operation()
    {
        // Found on the stand: the bridge turned it into «Некорректные входные данные».
        foreach (string operation in new[] { "contacts_set_remote_access_level", "identity_export_current_database_backup", "mesh_generate_pairing_invite" })
        {
            string said = RustBridge.MapRustErrorToRussian(new RustBridge.RustError("invalid_input",
                "raising remote access is not allowed while this computer is controlled remotely with limited access"), operation);
            Assert.Equal(RustBridge.LimitedAccessRefusal, said);
        }

        // Negative half: any other invalid input keeps its own text.
        Assert.NotEqual(RustBridge.LimitedAccessRefusal,
            RustBridge.MapRustErrorToRussian(new RustBridge.RustError("invalid_input", "bad"), "contacts_rename"));
    }

    [Fact]
    public void The_controller_is_told_when_its_input_was_kept_from_omni()
    {
        Assert.Contains("ограниченный доступ", MainWindow.DescribeSharerState("omni_protected", "PC")!);
        Assert.Null(MainWindow.DescribeSharerState("ready", "PC"));
    }

    [Fact]
    public void Only_a_session_raised_to_full_is_full()
    {
        Assert.True(new RemoteControlSession("owner", "approved", null, "full").IsFull);
        Assert.False(new RemoteControlSession("owner", "approved", null).IsFull);
    }
}
