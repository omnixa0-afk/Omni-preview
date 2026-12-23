namespace Omni.Windows.App.Presentation;

/// Where «Скачать выбранное» / «Скачать все» put each file in the folder picked
/// (docs/decisions/multi-file-messages.md): its own name, and «name (2).ext» when that is taken —
/// on disk or by another file of the same batch.
internal static class DownloadPaths
{
    internal static string Unique(string folder, string fileName, ISet<string> taken, Func<string, bool> exists)
    {
        string name = Path.GetFileName(fileName);
        if (string.IsNullOrWhiteSpace(name))
        {
            name = "file";
        }

        string stem = Path.GetFileNameWithoutExtension(name);
        string extension = Path.GetExtension(name);
        string candidate = Path.Combine(folder, name);
        for (int copy = 2; taken.Contains(candidate) || exists(candidate); copy++)
        {
            candidate = Path.Combine(folder, $"{stem} ({copy}){extension}");
        }

        taken.Add(candidate);
        return candidate;
    }
}
