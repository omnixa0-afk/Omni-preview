using System.Runtime.InteropServices;
using System.Text;

namespace Omni.Windows.App;

public sealed partial class MainWindow
{
    private const int OfnOverwritePrompt = 0x00000002;
    private const int OfnHideReadOnly = 0x00000004;
    private const int OfnNoChangeDir = 0x00000008;
    private const int OfnPathMustExist = 0x00000800;
    private const int OfnFileMustExist = 0x00001000;
    private const int OfnExplorer = 0x00080000;
    private const int OfnAllowMultiSelect = 0x00000200;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private sealed class OpenFileName
    {
        public int lStructSize;
        public nint hwndOwner;
        public nint hInstance;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string lpstrFilter = string.Empty;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string? lpstrCustomFilter;
        public int nMaxCustFilter;
        public int nFilterIndex;
        // A buffer of our own, not a string: a string comes back cut at the first zero, and the answer for
        // several files is the folder and the names with zeros between.
        public nint lpstrFile;
        public int nMaxFile;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string? lpstrFileTitle;
        public int nMaxFileTitle;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string? lpstrInitialDir;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string? lpstrTitle;
        public int Flags;
        public short nFileOffset;
        public short nFileExtension;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string? lpstrDefExt;
        public nint lCustData;
        public nint lpfnHook;
        [MarshalAs(UnmanagedType.LPWStr)]
        public string? lpTemplateName;
        public nint pvReserved;
        public int dwReserved;
        public int FlagsEx;
    }

    [DllImport("comdlg32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetOpenFileName([In, Out] OpenFileName openFileName);

    [DllImport("comdlg32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetSaveFileName([In, Out] OpenFileName openFileName);

    [DllImport("comdlg32.dll", CharSet = CharSet.Unicode)]
    private static extern int CommDlgExtendedError();

    private sealed record DesktopFileDialogFilter(string Label, string Pattern);

    private nint GetRequiredWindowHandle()
    {
        nint handle = WindowNative.GetWindowHandle(this);
        if (handle == IntPtr.Zero)
        {
            throw new InvalidOperationException(Loc.T("Не удалось определить активное окно приложения."));
        }

        return handle;
    }

    private static string BuildDialogFilter(IReadOnlyList<DesktopFileDialogFilter> filters)
    {
        if (filters.Count == 0)
        {
            return Loc.T("Все файлы (*.*)\0*.*\0\0");
        }

        StringBuilder builder = new();
        foreach (DesktopFileDialogFilter filter in filters)
        {
            builder.Append(filter.Label);
            builder.Append('\0');
            builder.Append(filter.Pattern);
            builder.Append('\0');
        }

        builder.Append('\0');
        return builder.ToString();
    }

    private static string NormalizeInitialDirectory(string? initialDirectory)
        => !string.IsNullOrWhiteSpace(initialDirectory) && Directory.Exists(initialDirectory)
            ? initialDirectory
            : Environment.GetFolderPath(Environment.SpecialFolder.MyDocuments);

    private const int OneFileChars = 1024;

    /// Runs the dialog with a buffer of `chars` that starts as `suggested`: the whole buffer as it came back,
    /// null when the dialog was cancelled or failed.
    private static string? RunFileDialog(OpenFileName dialog, Func<OpenFileName, bool> show, string suggested, int chars)
    {
        nint buffer = Marshal.AllocHGlobal(chars * sizeof(char));
        try
        {
            Marshal.Copy(suggested.PadRight(chars, '\0').ToCharArray(0, chars), 0, buffer, chars);
            dialog.lpstrFile = buffer;
            dialog.nMaxFile = chars;
            return show(dialog) ? Marshal.PtrToStringUni(buffer, chars) : null;
        }
        finally
        {
            Marshal.FreeHGlobal(buffer);
        }
    }

    private static string FinalizeDialogResult(string fileBuffer)
    {
        string result = fileBuffer.TrimEnd('\0');
        if (string.IsNullOrWhiteSpace(result))
        {
            throw new InvalidOperationException(Loc.T("Диалог выбора файла не вернул путь."));
        }

        return result;
    }

    private string? ShowDesktopOpenFileDialog(
        string title,
        IReadOnlyList<DesktopFileDialogFilter> filters,
        string? initialDirectory = null)
    {
        OpenFileName dialog = new()
        {
            lStructSize = Marshal.SizeOf<OpenFileName>(),
            hwndOwner = GetRequiredWindowHandle(),
            lpstrFilter = BuildDialogFilter(filters),
            lpstrInitialDir = NormalizeInitialDirectory(initialDirectory),
            lpstrTitle = title,
            Flags = OfnExplorer | OfnHideReadOnly | OfnNoChangeDir | OfnPathMustExist | OfnFileMustExist,
        };

        return RunFileDialog(dialog, GetOpenFileName, string.Empty, OneFileChars) is { } picked
            ? FinalizeDialogResult(picked)
            : CommDlgExtendedError() == 0
                ? null
                : throw new InvalidOperationException(
                    Loc.F("Диалог выбора файла завершился с кодом ошибки 0x{0:X4}.", CommDlgExtendedError()));
    }

    /// Several files at once (the attach button): the paths picked, empty when cancelled.
    private IReadOnlyList<string> ShowDesktopOpenFilesDialog(
        string title,
        IReadOnlyList<DesktopFileDialogFilter> filters,
        string? initialDirectory = null)
    {
        // Room for many long names: the dialog lists them all in this one buffer.
        const int bufferChars = 1 << 16;
        OpenFileName dialog = new()
        {
            lStructSize = Marshal.SizeOf<OpenFileName>(),
            hwndOwner = GetRequiredWindowHandle(),
            lpstrFilter = BuildDialogFilter(filters),
            lpstrInitialDir = NormalizeInitialDirectory(initialDirectory),
            lpstrTitle = title,
            Flags = OfnExplorer | OfnHideReadOnly | OfnNoChangeDir | OfnPathMustExist | OfnFileMustExist | OfnAllowMultiSelect,
        };

        if (RunFileDialog(dialog, GetOpenFileName, string.Empty, bufferChars) is not { } picked)
        {
            return CommDlgExtendedError() == 0
                ? Array.Empty<string>()
                : throw new InvalidOperationException(
                    Loc.F("Диалог выбора файла завершился с кодом ошибки 0x{0:X4}.", CommDlgExtendedError()));
        }

        return SplitMultiSelectResult(picked);
    }

    /// The multi-select answer: one full path, or the folder followed by the names, `\0` apart.
    internal static IReadOnlyList<string> SplitMultiSelectResult(string buffer)
    {
        int end = buffer.IndexOf("\0\0", StringComparison.Ordinal);
        string[] parts = (end < 0 ? buffer : buffer[..end]).Split('\0', StringSplitOptions.RemoveEmptyEntries);
        return parts.Length switch
        {
            0 => Array.Empty<string>(),
            1 => parts,
            _ => parts.Skip(1).Select(name => Path.Combine(parts[0], name)).ToArray(),
        };
    }

    private string? ShowDesktopSaveFileDialog(
        string title,
        string suggestedFileName,
        IReadOnlyList<DesktopFileDialogFilter> filters,
        string? defaultExtension = null,
        string? initialDirectory = null)
    {
        string initialDir = NormalizeInitialDirectory(initialDirectory);
        OpenFileName dialog = new()
        {
            lStructSize = Marshal.SizeOf<OpenFileName>(),
            hwndOwner = GetRequiredWindowHandle(),
            lpstrFilter = BuildDialogFilter(filters),
            lpstrInitialDir = initialDir,
            lpstrTitle = title,
            lpstrDefExt = string.IsNullOrWhiteSpace(defaultExtension)
                ? null
                : defaultExtension.TrimStart('.'),
            Flags = OfnExplorer | OfnHideReadOnly | OfnNoChangeDir | OfnPathMustExist | OfnOverwritePrompt,
        };

        return RunFileDialog(dialog, GetSaveFileName, Path.Combine(initialDir, suggestedFileName), OneFileChars) is { } picked
            ? FinalizeDialogResult(picked)
            : CommDlgExtendedError() == 0
                ? null
                : throw new InvalidOperationException(
                    Loc.F("Диалог сохранения файла завершился с кодом ошибки 0x{0:X4}.", CommDlgExtendedError()));
    }
}
