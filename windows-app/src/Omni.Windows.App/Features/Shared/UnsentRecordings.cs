using System;
using System.Collections.Generic;

namespace Omni.Windows.App.Features.Shared;

/// A voice or a video message that did not go: what was recorded, what it answers, and why it stayed.
internal sealed record UnsentRecording(VoiceRecording? Voice, VideoNoteRecording? Video, string? ReplyTo, string Why = "");

/// <summary>
/// The recordings that did not go, by chat. Minutes of speech cannot be typed again: they wait over the
/// field until sent or thrown away. In memory only, and gone with the profile.
/// </summary>
internal sealed class UnsentRecordings
{
    private readonly Dictionary<string, List<UnsentRecording>> waiting = new(StringComparer.Ordinal);

    /// It waits first: a second try that failed keeps its place.
    internal void Keep(string dialogKey, UnsentRecording recording)
    {
        if (!waiting.TryGetValue(dialogKey, out List<UnsentRecording>? list))
        {
            waiting[dialogKey] = list = [];
        }

        list.Insert(0, recording);
    }

    /// The one to show over the field.
    internal UnsentRecording? First(string? dialogKey)
        => dialogKey is not null && waiting.TryGetValue(dialogKey, out List<UnsentRecording>? list) ? list[0] : null;

    /// The shown one leaves: to be sent again, or thrown away.
    internal UnsentRecording? Take(string? dialogKey)
    {
        if (First(dialogKey) is not { } first)
        {
            return null;
        }

        List<UnsentRecording> list = waiting[dialogKey!];
        list.RemoveAt(0);
        if (list.Count == 0)
        {
            waiting.Remove(dialogKey!);
        }

        return first;
    }

    /// The chat goes by another key now.
    internal void Renamed(string? from, string to)
    {
        if (from is not null && !string.Equals(from, to, StringComparison.Ordinal) && waiting.Remove(from, out List<UnsentRecording>? list))
        {
            if (waiting.TryGetValue(to, out List<UnsentRecording>? there))
            {
                there.AddRange(list);
            }
            else
            {
                waiting[to] = list;
            }
        }
    }

    internal void Clear() => waiting.Clear();
}
