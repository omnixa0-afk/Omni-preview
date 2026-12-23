using Omni.Windows.App;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;
using Xunit;

namespace Omni.Windows.App.Tests;

/// Several files in one message (docs/decisions/multi-file-messages.md): the composer's draft, the
/// album laid out in the feed, where «Скачать выбранное» puts each file.
public sealed class MultiFileMessageTests
{
    private static AttachmentRecord File(string messageId, string name, string? albumId = null, int index = 0, int count = 0, bool photo = false)
        => new(
            messageId, name, 10, null, "00", "chacha20_poly1305_v1", "offered", 0, false, false, true, null, null,
            Presentation: photo ? new AttachmentPresentation("photo", 100, 100, null, null, null) : null,
            Album: albumId is null ? null : new AttachmentAlbum(albumId, index, count));

    private static MessageRow Row(string id, AttachmentRecord? file, bool outgoing = true)
    {
        MessageRow row = new(id) { IsOutgoing = outgoing };
        row.ApplyAttachment(file, string.Empty);
        return row;
    }

    [Fact]
    public void An_album_is_drawn_by_its_first_row_and_its_other_rows_draw_nothing()
    {
        MessageRow alone = Row("a", File("a", "a.txt"));
        MessageRow first = Row("p1", File("p1", "1.jpg", "al", 0, 3, photo: true));
        MessageRow second = Row("p2", File("p2", "2.jpg", "al", 1, 3, photo: true));
        MessageRow third = Row("f3", File("f3", "3.txt", "al", 2, 3));
        MessageRow[] feed = [alone, first, second, third];

        MessageRow.ComposeAlbums(feed);

        Assert.Equal(AlbumRole.None, alone.AlbumRole);
        Assert.Equal(AlbumRole.Head, first.AlbumRole);
        Assert.Equal([AlbumRole.Member, AlbumRole.Member], new[] { second.AlbumRole, third.AlbumRole });
        Assert.Equal(["p1", "p2"], first.AlbumPhotoRows.Select(r => r.MessageId));
        Assert.Equal(["f3"], first.AlbumFileRows.Select(r => r.MessageId));
        Assert.Equal(Microsoft.UI.Xaml.Visibility.Collapsed, second.RowVisibility);
        Assert.Equal(Microsoft.UI.Xaml.Visibility.Collapsed, first.SinglePhotoVisibility);
        // Forward and delete on the head take every file.
        Assert.Equal(3, MessageRow.WithAlbum(first).Count);
        Assert.Single(MessageRow.WithAlbum(alone));
    }

    [Fact]
    public void A_file_whose_album_has_no_neighbour_here_is_drawn_alone()
    {
        MessageRow lonely = Row("p1", File("p1", "1.jpg", "al", 0, 3, photo: true));
        MessageRow other = Row("x", File("x", "x.txt", "other", 0, 2));
        MessageRow.ComposeAlbums([lonely, other]);
        Assert.Equal(AlbumRole.None, lonely.AlbumRole);
        Assert.Equal(AlbumRole.None, other.AlbumRole);
        Assert.Equal(Microsoft.UI.Xaml.Visibility.Visible, lonely.SinglePhotoVisibility);
    }

    [Fact]
    public void Each_side_draws_its_own_album_even_with_the_same_id_next_to_each_other()
    {
        MessageRow mine = Row("m", File("m", "1.txt", "al", 0, 2), outgoing: true);
        MessageRow theirs = Row("t", File("t", "2.txt", "al", 1, 2), outgoing: false);
        MessageRow.ComposeAlbums([mine, theirs]);
        Assert.Equal(AlbumRole.None, mine.AlbumRole);
        Assert.Equal(AlbumRole.None, theirs.AlbumRole);
    }

    [Fact]
    public async Task The_draft_skips_the_same_file_twice_ticks_photo_for_a_picture_and_names_itself()
    {
        string dir = Path.Combine(Path.GetTempPath(), $"omni-draft-{Guid.NewGuid():N}");
        Directory.CreateDirectory(dir);
        try
        {
            string text = Path.Combine(dir, "a.txt");
            string picture = Path.Combine(dir, "b.jpg");
            System.IO.File.WriteAllText(text, "a");
            System.IO.File.WriteAllBytes(picture, [1, 2, 3]);
            DraftFiles draft = new();

            Assert.Equal(1, draft.Add([(text, null), (text, null)]));
            Assert.False(draft.AsMedia);
            Assert.Equal(1, draft.Add([(picture, null), (Path.Combine(dir, "missing.txt"), null)]));
            Assert.True(draft.AsMedia);
            Assert.Equal("2 файла", draft.Title());
            Assert.Equal([false, true], (await draft.ToOutgoingAsync()).Select(f => f.AsPhoto));

            draft.RemoveAt(1);
            Assert.False(draft.AsMedia);
            Assert.Equal("a.txt", draft.Title());
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    [Fact]
    public async Task A_video_goes_with_what_the_chat_shows_of_it_unless_unticked_or_unreadable()
    {
        string dir = Path.Combine(Path.GetTempPath(), $"omni-draft-{Guid.NewGuid():N}");
        Directory.CreateDirectory(dir);
        try
        {
            string film = Path.Combine(dir, "a.MP4");
            string broken = Path.Combine(dir, "b.mov");
            System.IO.File.WriteAllText(film, "a");
            System.IO.File.WriteAllText(broken, "b");
            DraftFiles draft = new();
            draft.Add([(film, null), (broken, null)]);
            AttachmentPresentation shown = new("video", 1920, 1080, null, 61_000);
            Task<AttachmentPresentation?> Describe(string path) => Task.FromResult(path == film ? shown : null);

            Assert.True(draft.AsMedia);
            Assert.Equal("Отправить как видео", draft.MediaTickText());
            Assert.Equal([shown, null], (await draft.ToOutgoingAsync(Describe)).Select(f => f.Video));

            draft.AsMedia = false;
            Assert.All(await draft.ToOutgoingAsync(Describe), f => Assert.Null(f.Video));
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    [Theory]
    [InlineData("offered", 0, null, "1:01 · 80.0 MB", true, false)]
    [InlineData("downloading", 20, null, "20.0 MB из 80.0 MB", true, true)]
    [InlineData("paused", 20, null, "Приостановлено, 25%", true, true)]
    [InlineData("waiting_for_reconnect", 20, null, "Ждём подключения", true, true)]
    [InlineData("downloaded", 80, "C:\\a.mp4", "1:01", false, false)]
    public void A_video_says_its_length_and_what_is_left_of_it(string state, int megabytes, string? path, string text, bool canToggle, bool canCancel)
    {
        AttachmentRecord file = File("v", "a.mp4", null, 0, 0) with
        {
            State = state,
            FileSizeBytes = 80L << 20,
            BytesTransferred = (long)megabytes << 20,
            LocalCopyPath = path,
            Presentation = new AttachmentPresentation("video", 1920, 1080, null, 61_000),
        };
        MessageRow row = Row("v", file, outgoing: false);

        Assert.Equal(text.Replace(".", System.Globalization.CultureInfo.CurrentCulture.NumberFormat.NumberDecimalSeparator), row.VideoBadgeText);
        Assert.Equal(canToggle, row.CanToggleDownload);
        Assert.Equal(canCancel, row.CanCancelDownload);
        Assert.Equal(Microsoft.UI.Xaml.Visibility.Visible, row.PictureSignVisibility);
        Assert.Null(row.PhotoLocalPath);
        Assert.True(row.AlbumItemIsPicture);
    }

    [Fact]
    public void A_picture_claiming_to_be_a_strip_does_not_stretch_the_chat()
        => Assert.Equal((120d, 340d), MainWindowPresentation.FitPhotoInBubble(1, 16_384));

    [Theory]
    [InlineData(1, "файл")]
    [InlineData(3, "файла")]
    [InlineData(5, "файлов")]
    [InlineData(11, "файлов")]
    [InlineData(21, "файл")]
    [InlineData(112, "файлов")]
    public void Files_are_counted_in_russian(int count, string word) => Assert.Equal(word, DraftFiles.FileWord(count));

    [Fact]
    public void A_name_taken_on_disk_or_by_the_same_batch_gets_a_number()
    {
        HashSet<string> taken = new(StringComparer.OrdinalIgnoreCase);
        string folder = Path.Combine("C:", "Downloads");
        HashSet<string> onDisk = new(StringComparer.OrdinalIgnoreCase) { Path.Combine(folder, "report.pdf") };

        Assert.Equal(Path.Combine(folder, "report (2).pdf"), DownloadPaths.Unique(folder, "report.pdf", taken, onDisk.Contains));
        Assert.Equal(Path.Combine(folder, "report (3).pdf"), DownloadPaths.Unique(folder, "report.pdf", taken, onDisk.Contains));
        Assert.Equal(Path.Combine(folder, "photo.jpg"), DownloadPaths.Unique(folder, "photo.jpg", taken, onDisk.Contains));
        // A name never leaves the folder.
        Assert.Equal(Path.Combine(folder, "evil.txt"), DownloadPaths.Unique(folder, @"..\..\evil.txt", taken, onDisk.Contains));
    }

    [Fact]
    public void The_open_dialog_answer_is_one_path_or_a_folder_and_names()
    {
        Assert.Equal([@"C:\a\one.txt"], MainWindow.SplitMultiSelectResult("C:\\a\\one.txt\0\0\0"));
        Assert.Equal([@"C:\a\x.txt", @"C:\a\y.jpg"], MainWindow.SplitMultiSelectResult("C:\\a\0x.txt\0y.jpg\0\0\0"));
        Assert.Empty(MainWindow.SplitMultiSelectResult("\0\0"));
    }
}
