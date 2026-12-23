using System.ComponentModel;
using System.Diagnostics;
using System.Security.Principal;

namespace Omni.Windows.App.Core;

/// The system's elevation prompt as the owner's confirmation (docs/decisions/remote-control-v2.md §1):
/// raising a contact's remote access to full goes through it. This exe starts itself elevated as a
/// helper that only checks it really runs elevated and exits; nothing else runs with those rights.
/// A program started by someone controlling the computer with limited access cannot answer the prompt
/// for the owner — unless this computer's UAC is set to elevate without asking, which is the machine's
/// own setting (the decision records it as an accepted risk).
internal static class ElevationConsent
{
    internal const string CheckKind = "elevation-check";

    private const int ErrorCancelled = 1223;

    internal enum Answer
    {
        Confirmed,
        Declined,
        Failed,
    }

    /// Shows the prompt and waits for it; off the UI thread.
    internal static Task<Answer> AskAsync() => Task.Run(() =>
    {
        try
        {
            using Process? helper = Process.Start(new ProcessStartInfo
            {
                FileName = Environment.ProcessPath,
                Arguments = $"--run-helper {CheckKind}",
                UseShellExecute = true,
                Verb = "runas",
                WindowStyle = ProcessWindowStyle.Hidden,
            });
            if (helper is null)
            {
                return Answer.Failed;
            }

            return helper.WaitForExit(60_000) && helper.ExitCode == 0 ? Answer.Confirmed : Answer.Failed;
        }
        catch (Win32Exception ex) when (ex.NativeErrorCode == ErrorCancelled)
        {
            return Answer.Declined;
        }
        catch (Exception)
        {
            return Answer.Failed;
        }
    });

    /// The helper side: 0 only when this process runs elevated.
    internal static int RunCheck()
    {
        using WindowsIdentity identity = WindowsIdentity.GetCurrent();
        return new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator) ? 0 : 1;
    }
}
