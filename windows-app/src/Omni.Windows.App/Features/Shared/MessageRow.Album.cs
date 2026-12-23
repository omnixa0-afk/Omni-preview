using Microsoft.UI.Xaml;

namespace Omni.Windows.App.Features.Shared;

/// A message's place in an album (docs/decisions/multi-file-messages.md). Each file of an album is a
/// message of its own; the first of them in the feed (the head) draws them all — pictures in a grid,
/// other files listed — and the rest of the album's rows draw nothing. Each file keeps its own row
/// behind the scenes: its state, its menu, its own pick in selection.
public enum AlbumRole
{
    /// Not in an album, or the only file of its album here: drawn as a message of its own.
    None,
    /// The first file of an album in the feed: draws the whole album.
    Head,
    /// Another file of an album: drawn by its head.
    Member,
}

public partial class MessageRow
{
    private AlbumRole albumRole;
    private IReadOnlyList<MessageRow> albumRows = [];
    private IReadOnlyList<MessageRow> albumPhotoRows = [];
    private IReadOnlyList<MessageRow> albumFileRows = [];

    /// The album this message's file was sent in; null when it went alone.
    internal string? AlbumId { get; private set; }

    internal int AlbumIndex { get; private set; }

    /// In an album, this file is drawn as a picture in the grid (not as a file line).
    public bool AlbumItemIsPicture { get; private set; }

    public AlbumRole AlbumRole
    {
        get => albumRole;
        private set
        {
            if (SetField(ref albumRole, value))
            {
                OnPropertyChanged(nameof(RowVisibility));
                OnPropertyChanged(nameof(AlbumVisibility));
                OnPropertyChanged(nameof(SinglePhotoVisibility));
                OnPropertyChanged(nameof(SingleFileVisibility));
            }
        }
    }

    /// A member of an album draws nothing: its head shows it.
    public Visibility RowVisibility => albumRole == AlbumRole.Member ? Visibility.Collapsed : Visibility.Visible;

    public Visibility AlbumVisibility => albumRole == AlbumRole.Head ? Visibility.Visible : Visibility.Collapsed;

    /// The one photo of a message not drawn as an album.
    public Visibility SinglePhotoVisibility =>
        albumRole == AlbumRole.Head ? Visibility.Collapsed : PhotoVisibility;

    /// The one file line of a message not drawn as an album.
    public Visibility SingleFileVisibility =>
        albumRole == AlbumRole.Head ? Visibility.Collapsed : AttachmentFileVisibility;

    /// The head's album, in the album's order (the head among them): every file's own row.
    internal IReadOnlyList<MessageRow> AlbumRows => albumRows;

    public IReadOnlyList<MessageRow> AlbumPhotoRows
    {
        get => albumPhotoRows;
        private set => SetField(ref albumPhotoRows, value);
    }

    public IReadOnlyList<MessageRow> AlbumFileRows
    {
        get => albumFileRows;
        private set => SetField(ref albumFileRows, value);
    }

    public Visibility AlbumPhotosVisibility => albumPhotoRows.Count > 0 ? Visibility.Visible : Visibility.Collapsed;

    public Visibility AlbumFilesVisibility => albumFileRows.Count > 0 ? Visibility.Visible : Visibility.Collapsed;

    /// A picture in the album grid: one column when alone, two side by side otherwise.
    public double AlbumPhotoSide => albumPhotoRows.Count == 1 ? 296d : 146d;

    /// Picked in selection.
    internal bool IsPicked => isSelected;

    /// The record of this message's file, if it has one (what «Скачать» saves).
    internal Core.AttachmentRecord? Attachment { get; private set; }

    /// In selection, an album's file shows its own tick.
    public Visibility AlbumItemSelectedVisibility => isSelected ? Visibility.Visible : Visibility.Collapsed;

    private void SetAlbum(AlbumRole role, IReadOnlyList<MessageRow> rows)
    {
        AlbumRole = role;
        albumRows = rows;
        AlbumPhotoRows = role == AlbumRole.Head ? rows.Where(r => r.AlbumItemIsPicture).ToList() : [];
        AlbumFileRows = role == AlbumRole.Head ? rows.Where(r => !r.AlbumItemIsPicture).ToList() : [];
        OnPropertyChanged(nameof(AlbumPhotosVisibility));
        OnPropertyChanged(nameof(AlbumFilesVisibility));
        OnPropertyChanged(nameof(AlbumPhotoSide));
        OnPropertyChanged(nameof(SinglePhotoVisibility));
        OnPropertyChanged(nameof(SingleFileVisibility));
    }

    /// What a message's own action (forward, delete) takes: an album's head, all of its files.
    internal static IReadOnlyList<MessageRow> WithAlbum(MessageRow row)
        => row.AlbumRole == AlbumRole.Head && row.albumRows.Count > 0 ? row.albumRows : [row];

    /// Lays the feed's albums out: the files of one album that stand next to each other in the feed
    /// (same album, same side) become one head and its members; a file whose album has no other file
    /// here is drawn alone. Run after every change of the feed.
    internal static void ComposeAlbums(IReadOnlyList<MessageRow> feed)
    {
        int at = 0;
        while (at < feed.Count)
        {
            MessageRow first = feed[at];
            int end = at + 1;
            if (first.AlbumId is { } album)
            {
                while (end < feed.Count &&
                       string.Equals(feed[end].AlbumId, album, StringComparison.Ordinal) &&
                       feed[end].IsOutgoing == first.IsOutgoing)
                {
                    end++;
                }
            }

            if (end - at < 2)
            {
                first.SetAlbum(AlbumRole.None, []);
            }
            else
            {
                List<MessageRow> rows = feed.Skip(at).Take(end - at).OrderBy(row => row.AlbumIndex).ToList();
                first.SetAlbum(AlbumRole.Head, rows);
                for (int member = at + 1; member < end; member++)
                {
                    feed[member].SetAlbum(AlbumRole.Member, []);
                }
                // The end of a run (the avatar, the wider gap) is where the album ends: its last
                // row draws nothing.
                first.IsRunTail = feed[end - 1].IsRunTail;
            }

            at = end;
        }
    }
}
