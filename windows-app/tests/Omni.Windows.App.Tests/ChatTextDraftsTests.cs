using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Shared;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class ChatTextDraftsTests
{
    [Fact]
    public void Text_typed_for_one_chat_waits_there_and_does_not_follow_into_the_next()
    {
        ChatTextDrafts drafts = new();
        Assert.Equal("", drafts.Open("a", ""));
        Assert.Equal("", drafts.Open("b", "for a"));
        Assert.Equal("for a", drafts.Open("a", "for b"));
        Assert.Equal("for b", drafts.Open("b", ""));
        Assert.Equal("", drafts.Open("a", "for b"));
    }

    [Fact]
    public void A_line_that_went_leaves_and_one_typed_after_it_stays()
    {
        ChatTextDrafts drafts = new();
        drafts.Open("a", "");
        Assert.Equal("", drafts.Sent("a", "hello", " hello "));
        Assert.Equal("next", drafts.Sent("a", "hello", "next"));

        // The chat was left while the files were being prepared.
        drafts.Open("b", "hello");
        Assert.Equal("for b", drafts.Sent("a", "hello", "for b"));
        Assert.Equal("", drafts.Open("a", "for b"));
    }

    [Fact]
    public void The_text_stays_with_a_chat_whose_key_changed()
    {
        ChatTextDrafts drafts = new();
        drafts.Open("instance", "");
        drafts.Renamed("instance", "account");
        Assert.Equal("typed", drafts.Open("account", "typed"));
    }

    [Fact]
    public void An_answer_that_did_not_go_waits_in_its_own_chat()
    {
        ChatTextDrafts drafts = new();
        drafts.Open("a", "");
        Assert.Equal("typed\nanswer", drafts.Returned("a", "answer", "typed"));
        Assert.Equal("for a", drafts.Returned("b", "answer", "for a"));
        Assert.Equal("answer", drafts.Open("b", "for a"));
    }

    [Fact]
    public void A_recording_that_did_not_go_waits_in_its_chat_until_taken()
    {
        UnsentRecordings unsent = new();
        UnsentRecording first = new(new VoiceRecording([1], []), null, null, "no room");
        UnsentRecording second = new(null, new VideoNoteRecording([2], []), "m1", "no room");
        unsent.Keep("a", first);
        unsent.Keep("a", second);
        Assert.Null(unsent.First("b"));
        Assert.Null(unsent.First(null));
        unsent.Renamed("a", "account");
        Assert.Same(second, unsent.Take("account"));
        Assert.Same(first, unsent.Take("account"));
        Assert.Null(unsent.Take("account"));
        unsent.Keep("a", first);
        unsent.Clear();
        Assert.Null(unsent.First("a"));
    }

    [Fact]
    public void A_send_that_stopped_half_way_names_what_went_and_what_did_not()
    {
        List<OutgoingFile> files = [new("c:/1.png", null, true), new("c:/2.png", "кадр.png", true), new("c:/3.txt", null, false)];
        RustBridge.SendAttachmentsOutcome half = System.Text.Json.JsonSerializer.Deserialize(
            """{"sent":[2,0],"stopped":{"file":1,"reason":{"kind":"invalid_input","message":"bad"}}}""",
            OmniJsonSerializerContext.Default.SendAttachmentsOutcome)!;
        Assert.Equal(["c:/3.txt", "c:/1.png"], half.PathsOf(files));
        string? said = half.Partly(files, "send_attachments");
        Assert.Contains("кадр.png", said);
        Assert.Null(new RustBridge.SendAttachmentsOutcome([0, 1, 2]).Partly(files, "send_attachments"));
    }
}
