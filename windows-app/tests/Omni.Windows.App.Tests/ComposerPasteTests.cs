using Omni.Windows.App.Features.Shared;
using Xunit;

namespace Omni.Windows.App.Tests;

/// Ctrl+V in the chat composer: copied files and a bare picture attach; anything carrying text pastes
/// as text (a copy from Word or a page brings a picture of the text too).
public sealed class ComposerPasteTests
{
    [Fact]
    public void Copied_files_attach_even_with_text_alongside()
    {
        Assert.True(DroppedFiles.PasteAttaches(hasFiles: true, hasPicture: false, hasText: false));
        Assert.True(DroppedFiles.PasteAttaches(hasFiles: true, hasPicture: false, hasText: true));
    }

    [Fact]
    public void A_picture_attaches_only_when_no_text_came_with_it()
    {
        Assert.True(DroppedFiles.PasteAttaches(hasFiles: false, hasPicture: true, hasText: false));
        Assert.False(DroppedFiles.PasteAttaches(hasFiles: false, hasPicture: true, hasText: true));
    }

    [Fact]
    public void Plain_text_and_an_empty_clipboard_are_left_to_the_text_box()
    {
        Assert.False(DroppedFiles.PasteAttaches(hasFiles: false, hasPicture: false, hasText: true));
        Assert.False(DroppedFiles.PasteAttaches(hasFiles: false, hasPicture: false, hasText: false));
    }
}
