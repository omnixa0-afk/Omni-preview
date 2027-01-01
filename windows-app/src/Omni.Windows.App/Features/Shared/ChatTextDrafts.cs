using System.Collections.Generic;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// What was typed and not sent, by chat. One input field serves every chat: without this a line typed for
/// one person stood in the field of the next chat opened, and Enter sent it there.
/// </summary>
internal sealed class ChatTextDrafts
{
    private readonly Dictionary<string, string> texts = new(StringComparer.Ordinal);

    /// The chat the text in the field belongs to.
    internal string? Owner { get; private set; }

    /// Another chat takes the field: `inField` is kept for the one that had it. Returns the text to show.
    internal string Open(string dialogKey, string inField)
    {
        if (string.Equals(Owner, dialogKey, StringComparison.Ordinal))
        {
            return inField;
        }

        if (Owner is not null && !string.IsNullOrWhiteSpace(inField))
        {
            texts[Owner] = inField;
        }

        Owner = dialogKey;
        return texts.Remove(dialogKey, out string? kept) ? kept : string.Empty;
    }

    /// The open chat goes by another key now (its contact's account became known).
    internal void Renamed(string? from, string to)
    {
        if (from is not null && string.Equals(Owner, from, StringComparison.Ordinal))
        {
            Owner = to;
        }
    }

    /// `body` typed in `owner`'s chat went. Returns the text to leave in the field: what was typed after it stays.
    internal string Sent(string? owner, string body, string inField)
    {
        if (string.Equals(Owner, owner, StringComparison.Ordinal))
        {
            return inField.Trim() == body ? string.Empty : inField;
        }

        if (owner is not null && texts.TryGetValue(owner, out string? kept) && kept.Trim() == body)
        {
            texts.Remove(owner);
        }

        return inField;
    }

    /// `body` was to go into `owner`'s chat from outside its field and did not: it waits there, after what
    /// is typed. Returns the text to show in the field.
    internal string Returned(string owner, string body, string inField)
    {
        bool shown = string.Equals(Owner, owner, StringComparison.Ordinal);
        string there = shown ? inField : texts.GetValueOrDefault(owner, string.Empty);
        string both = string.IsNullOrWhiteSpace(there) ? body : there + "\n" + body;
        if (shown)
        {
            return both;
        }

        texts[owner] = both;
        return inField;
    }

    internal bool HasUnsent(string inField) => texts.Count > 0 || !string.IsNullOrWhiteSpace(inField);

    internal void Clear()
    {
        texts.Clear();
        Owner = null;
    }
}
