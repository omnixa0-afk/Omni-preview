using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Shared;

/// One file waiting in the composer.
internal sealed record DraftFile(string Path, string Name, long Size, bool PhotoCandidate, bool VideoCandidate)
{
    /// Something the chat can show rather than list.
    internal bool MediaCandidate => PhotoCandidate || VideoCandidate;
}

/// The files about to go from a composer, 1:1 or group (docs/decisions/multi-file-messages.md):
/// picked, dropped or pasted, any number up to <see cref="Max"/>; the core sends them as albums of
/// up to 12, photos and videos apart from files. One tick for all of them, as in Telegram.
internal sealed class DraftFiles
{
    /// The most files one send takes (the core's `SEND_FILES_MAX`).
    internal const int Max = 120;

    private readonly List<DraftFile> files = new();

    internal IReadOnlyList<DraftFile> Files => files;

    internal bool IsEmpty => files.Count == 0;

    internal bool AnyMediaCandidate => files.Any(file => file.MediaCandidate);

    /// Pictures go as photos and videos as videos, unless unticked: then all are files.
    internal bool AsMedia { get; set; }

    /// What the tick says: only a photo is compressed, a video goes as it is.
    internal string MediaTickText()
        => !files.Any(file => file.VideoCandidate) ? Loc.T("Сжать как фото")
            : !files.Any(file => file.PhotoCandidate) ? Loc.T("Отправить как видео")
            : Loc.T("Отправить как фото и видео");

    /// Adds the files that exist and are not here yet, up to <see cref="Max"/>; how many came in.
    internal int Add(IEnumerable<(string Path, string? Name)> picked)
    {
        bool hadMedia = AnyMediaCandidate;
        int added = 0;
        foreach ((string path, string? name) in picked)
        {
            if (files.Count >= Max)
            {
                break;
            }

            FileInfo info = new(path);
            if (!info.Exists || files.Any(file => string.Equals(file.Path, info.FullName, StringComparison.OrdinalIgnoreCase)))
            {
                continue;
            }

            string shown = string.IsNullOrWhiteSpace(name) ? info.Name : name;
            files.Add(new DraftFile(info.FullName, shown, info.Length, MainWindowPresentation.CanSendAsPhoto(shown, info.Length), VideoFiles.IsVideoName(shown)));
            added++;
        }

        if (!hadMedia && AnyMediaCandidate)
        {
            AsMedia = true;
        }
        return added;
    }

    internal DraftFile? RemoveAt(int index)
    {
        if (index < 0 || index >= files.Count)
        {
            return null;
        }

        DraftFile removed = files[index];
        files.RemoveAt(index);
        if (!AnyMediaCandidate)
        {
            AsMedia = false;
        }
        return removed;
    }

    /// Empties the draft; the files that were in it.
    internal IReadOnlyList<DraftFile> Clear()
    {
        List<DraftFile> was = files.ToList();
        files.Clear();
        AsMedia = false;
        return was;
    }

    /// What the core sends: each picture as a photo and each video as a video when the tick is on. Looks
    /// into the videos, so it takes a moment; `describe` is for tests.
    internal async Task<List<OutgoingFile>> ToOutgoingAsync(Func<string, Task<AttachmentPresentation?>>? describe = null)
    {
        describe ??= VideoFiles.DescribeAsync;
        bool asMedia = AsMedia;
        List<OutgoingFile> outgoing = [];
        foreach (DraftFile file in files.ToList())
        {
            AttachmentPresentation? video = asMedia && file.VideoCandidate ? await describe(file.Path) : null;
            outgoing.Add(new OutgoingFile(file.Path, file.Name, asMedia && file.PhotoCandidate, video));
        }

        return outgoing;
    }

    /// The draft's title: the one file's name, or «3 файла» / «5 фото».
    internal string Title()
    {
        if (files.Count == 1)
        {
            return files[0].Name;
        }

        bool allPhotos = AsMedia && files.All(file => file.PhotoCandidate);
        return allPhotos ? Loc.F("{0} фото", files.Count) : $"{files.Count} {FileWord(files.Count)}";
    }

    internal long TotalSize => files.Sum(file => file.Size);

    /// «файл», «файла», «файлов» for a count.
    internal static string FileWord(int count)
    {
        int lastTwo = count % 100;
        int last = count % 10;
        if (lastTwo is >= 11 and <= 14)
        {
            return Loc.T("файлов");
        }

        return last switch
        {
            1 => Loc.T("файл"),
            2 or 3 or 4 => Loc.T("файла"),
            _ => Loc.T("файлов"),
        };
    }
}
