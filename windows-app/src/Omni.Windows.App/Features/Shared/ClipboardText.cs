using System.Runtime.InteropServices;
using Omni.Windows.App.Core;
using Windows.ApplicationModel.DataTransfer;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// Text into the clipboard. One program at a time has it open: while another does (a clipboard manager, Remote
/// Desktop), Windows refuses, and that refusal out of a button's handler closed the app.
/// </summary>
internal static class ClipboardText
{
    private const int Attempts = 5;
    private const int BetweenAttemptsMs = 40;

    internal static string Busy => Loc.T("Буфер обмена занят другой программой. Попробуйте ещё раз.");

    /// <summary>False: it stayed busy, nothing was copied.</summary>
    internal static bool Set(string text)
    {
        DataPackage package = new();
        package.SetText(text);
        for (int attempt = 1; ; attempt++)
        {
            try
            {
                Clipboard.SetContent(package);
                return true;
            }
            catch (COMException) when (attempt < Attempts)
            {
                Thread.Sleep(BetweenAttemptsMs);
            }
            catch (COMException ex)
            {
                AppTrace.Write("clipboard", ex.Message);
                return false;
            }
        }
    }
}
