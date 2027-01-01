using Microsoft.UI.Input;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Windows.System;
using Windows.UI.Core;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// The composer (see MessageComposer.xaml). <see cref="SendRequested"/> comes from the button and
/// from Enter alike, and from Enter only while the send button is enabled; <see cref="Above"/>
/// takes the host's lines over the field. Where the host gives <see cref="SetMentionCandidates"/>,
/// `@` in the field offers whom to name; <see cref="TakeMentions"/> says who was chosen.
/// </summary>
public sealed partial class MessageComposer : UserControl
{
    public static readonly DependencyProperty AboveProperty = DependencyProperty.Register(
        nameof(Above), typeof(object), typeof(MessageComposer),
        new PropertyMetadata(null, (d, e) => ((MessageComposer)d).AbovePart.Content = e.NewValue));

    public MessageComposer()
    {
        InitializeComponent();
        // The microphone follows what the paperclip says of this conversation.
        AttachPart.RegisterPropertyChangedCallback(IsEnabledProperty, (_, _) => UpdateMic());
        Unloaded += (_, _) => CancelVoice();
        WireRecording();
        SizeChanged += (_, _) => PlaceFloating();
        UpdateMic();
    }

    public object? Above
    {
        get => GetValue(AboveProperty);
        set => SetValue(AboveProperty, value);
    }

    /// The paperclip; off where the conversation cannot take files (a group we are no longer in).
    public bool ShowAttach
    {
        get => attachWanted;
        set
        {
            attachWanted = value;
            AttachPart.Visibility = value && !Recording ? Visibility.Visible : Visibility.Collapsed;
            UpdateMic();
        }
    }

    private bool attachWanted = true;

    public event EventHandler? SendRequested;

    /// The cross on the file about to go.
    public event EventHandler? DraftRemoveRequested;

    /// «Сжать как фото» ticked (true) or unticked.
    public event EventHandler<bool>? DraftAsMediaChanged;

    private bool showingDraft;

    /// One of several files taken out of the draft by its own cross: its place in the list.
    public event EventHandler<int>? DraftFileRemoveRequested;

    /// The files about to go. One file: its name and size, a picture shows itself. Several: «5 фото»
    /// or «3 файла» with the total, and each file listed with its cross. The tick shows
    /// when there is a picture or a video among them and covers all of them.
    internal void ShowDraft(DraftFiles draft)
    {
        if (draft.IsEmpty)
        {
            ClearDraft();
            return;
        }

        showingDraft = true;
        IReadOnlyList<DraftFile> files = draft.Files;
        DraftFile? picture = files.FirstOrDefault(file => file.PhotoCandidate);
        DraftNamePart.Text = draft.Title();
        DraftSizePart.Text = Presentation.MainWindowPresentation.FormatFileSize(draft.TotalSize);
        DraftAsMediaPart.Visibility = draft.AnyMediaCandidate ? Visibility.Visible : Visibility.Collapsed;
        DraftAsMediaPart.Content = draft.MediaTickText();
        DraftAsMediaPart.IsChecked = draft.AsMedia;
        DraftThumbnailPart.LocalPath = picture?.Path;
        DraftThumbnailPart.Visibility = picture is not null ? Visibility.Visible : Visibility.Collapsed;
        DraftFileIconPart.Visibility = picture is not null ? Visibility.Collapsed : Visibility.Visible;
        DraftRemovePart.SetValue(Microsoft.UI.Xaml.Automation.AutomationProperties.NameProperty,
            files.Count > 1 ? Loc.T("Убрать все вложения") : Loc.T("Убрать вложение"));
        ToolTipService.SetToolTip(DraftRemovePart, files.Count > 1 ? Loc.T("Убрать все") : null);

        DraftListPart.Children.Clear();
        if (files.Count > 1)
        {
            for (int index = 0; index < files.Count; index++)
            {
                DraftListPart.Children.Add(DraftRow(files[index], index));
            }
        }
        DraftListScrollPart.Visibility = files.Count > 1 ? Visibility.Visible : Visibility.Collapsed;
        DraftPart.Visibility = Visibility.Visible;
        showingDraft = false;
        UpdateMic();
    }

    private Grid DraftRow(DraftFile file, int index)
    {
        Grid row = new() { ColumnSpacing = 8 };
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = new GridLength(1, GridUnitType.Star) });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        row.ColumnDefinitions.Add(new ColumnDefinition { Width = GridLength.Auto });
        row.Children.Add(new TextBlock
        {
            Text = file.Name,
            FontSize = 12.5,
            VerticalAlignment = VerticalAlignment.Center,
            TextTrimming = TextTrimming.CharacterEllipsis,
        });
        TextBlock size = new()
        {
            Text = Presentation.MainWindowPresentation.FormatFileSize(file.Size),
            FontSize = 12,
            Opacity = 0.7,
            VerticalAlignment = VerticalAlignment.Center,
        };
        Grid.SetColumn(size, 1);
        row.Children.Add(size);
        Button remove = new()
        {
            Width = 28,
            Height = 28,
            Padding = new Thickness(0),
            Tag = index,
            Style = (Style)Application.Current.Resources["GhostIconButtonStyle"],
            Content = new FontIcon { FontSize = 11, Glyph = "\uE711" },
        };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(remove, Loc.F("Убрать {0}", file.Name));
        remove.Click += (_, _) => DraftFileRemoveRequested?.Invoke(this, index);
        Grid.SetColumn(remove, 2);
        row.Children.Add(remove);
        return row;
    }

    public void ClearDraft()
    {
        DraftPart.Visibility = Visibility.Collapsed;
        DraftThumbnailPart.LocalPath = null;
        DraftListPart.Children.Clear();
        UpdateMic();
    }

    private void OnDraftRemoveClicked(object sender, RoutedEventArgs e) => DraftRemoveRequested?.Invoke(this, EventArgs.Empty);

    private void OnDraftAsMediaToggled(object sender, RoutedEventArgs e)
    {
        if (!showingDraft)
        {
            DraftAsMediaChanged?.Invoke(this, DraftAsMediaPart.IsChecked == true);
        }
    }

    /// The cross on the message being answered.
    public event EventHandler? ReplyDismissed;

    /// The message the next one answers: whose it is and how it began.
    public void ShowReply(string author, string text)
    {
        ReplyAuthorPart.Text = author;
        ReplyTextPart.Text = text.ReplaceLineEndings(" ");
        ReplyPart.Visibility = Visibility.Visible;
        InputPart.Focus(FocusState.Programmatic);
    }

    public void ClearReply() => ReplyPart.Visibility = Visibility.Collapsed;

    /// The recording of this chat that did not go; null — none.
    internal void ShowUnsent(UnsentRecording? recording)
    {
        UnsentPart.Visibility = recording is null ? Visibility.Collapsed : Visibility.Visible;
        if (recording is not null)
        {
            UnsentTextPart.Text = recording.Voice is not null
                ? Loc.F("Голосовое не отправилось: {0}", recording.Why)
                : Loc.F("Видеосообщение не отправилось: {0}", recording.Why);
        }
    }

    /// «Отправить ещё раз» and the cross of the recording that did not go.
    public event EventHandler? UnsentRetryRequested;
    public event EventHandler? UnsentDropRequested;

    private void OnUnsentRetryClicked(object sender, RoutedEventArgs e) => UnsentRetryRequested?.Invoke(this, EventArgs.Empty);

    private void OnUnsentDropClicked(object sender, RoutedEventArgs e) => UnsentDropRequested?.Invoke(this, EventArgs.Empty);

    /// Into the message box, the way the focus came (keys or mouse).
    public void FocusInput(FocusState how) => InputPart.Focus(how);

    private void OnReplyDismissClicked(object sender, RoutedEventArgs e) => ReplyDismissed?.Invoke(this, EventArgs.Empty);

    public event EventHandler? AttachRequested;

    /// Ctrl+V brought files or a picture (`DroppedFiles.PasteAttaches`): the field typed nothing, the
    /// conversation attaches them as a drop would.
    public event EventHandler<global::Windows.ApplicationModel.DataTransfer.DataPackageView>? FilesPasted;

    private void OnInputPaste(object sender, TextControlPasteEventArgs e)
    {
        global::Windows.ApplicationModel.DataTransfer.DataPackageView view;
        try
        {
            view = global::Windows.ApplicationModel.DataTransfer.Clipboard.GetContent();
        }
        catch (Exception)
        {
            // Another program holds the clipboard open: let the box paste what it can, as it would.
            return;
        }

        if (FilesPasted is not null && DroppedFiles.PasteAttaches(view))
        {
            e.Handled = true;
            FilesPasted.Invoke(this, view);
        }
    }

    // ---- `@` -------------------------------------------------------------------------------------

    /// How many letters may follow `@` while still looking for a name: names can have spaces.
    private const int MentionQueryMax = 40;

    private const int MentionRowsShown = 6;

    private IReadOnlyList<MentionCandidate> mentionCandidates = [];
    private readonly List<MentionCandidate> mentionsChosen = [];
    private int mentionStart = -1;

    /// Who a line here can name; none: `@` is a plain letter.
    public void SetMentionCandidates(IReadOnlyList<MentionCandidate> candidates)
    {
        mentionCandidates = MentionCandidate.Distinct(candidates);
        if (candidates.Count == 0)
        {
            CloseMentions();
        }
    }

    /// The accounts chosen from the list whose name is still in the text, in the order chosen. The core
    /// binds the rest of the names and refuses one it cannot tell (`resolve_mentions`).
    public List<string> TakeMentions()
    {
        string text = InputPart.Text ?? string.Empty;
        return mentionsChosen
            .Where(chosen => text.Contains("@" + chosen.Name, StringComparison.OrdinalIgnoreCase))
            .Select(chosen => chosen.Account)
            .ToList();
    }

    /// Put a member's name at the start of the line, as if chosen from the list; an answer to an agent
    /// addresses it this way.
    public void AddressTo(MentionCandidate candidate)
    {
        string text = InputPart.Text ?? string.Empty;
        if (mentionsChosen.Any(chosen => chosen.Account == candidate.Account) && text.Contains("@" + candidate.Name, StringComparison.OrdinalIgnoreCase))
        {
            return;
        }

        mentionsChosen.Add(candidate);
        InputPart.Text = $"@{candidate.Name} {text}";
        InputPart.SelectionStart = InputPart.Text.Length;
    }

    private void OnInputTextChanged(object sender, TextChangedEventArgs e)
    {
        if (string.IsNullOrEmpty(InputPart.Text))
        {
            mentionsChosen.Clear();
        }

        UpdateMentions();
        UpdateMic();
        TextEdited?.Invoke(this, EventArgs.Empty);
    }

    /// The text changed, by a person or by the host.
    public event EventHandler? TextEdited;

    private void OnInputSelectionChanged(object sender, RoutedEventArgs e) => UpdateMentions();

    private void UpdateMentions()
    {
        if (mentionCandidates.Count == 0)
        {
            return;
        }

        string text = InputPart.Text ?? string.Empty;
        int caret = Math.Min(InputPart.SelectionStart, text.Length);
        int at = -1;
        for (int i = caret - 1; i >= 0 && caret - i <= MentionQueryMax + 1; i--)
        {
            if (text[i] is '\r' or '\n')
            {
                break;
            }

            if (text[i] == '@')
            {
                at = i;
                break;
            }
        }

        // `a@b` is an address, not a mention.
        if (at < 0 || InputPart.SelectionLength > 0 || (at > 0 && !char.IsWhiteSpace(text[at - 1])))
        {
            CloseMentions();
            return;
        }

        string query = text[(at + 1)..caret];
        List<MentionCandidate> fit = mentionCandidates
            .Where(c => c.Name.Contains(query, StringComparison.CurrentCultureIgnoreCase) ||
                        c.Note.Contains(query, StringComparison.CurrentCultureIgnoreCase))
            .OrderByDescending(c => c.Name.StartsWith(query, StringComparison.CurrentCultureIgnoreCase))
            .Take(MentionRowsShown)
            .ToList();
        // A name typed out whole, and nothing more to offer for it: the list is done.
        if (fit.Count == 0 || (fit.Count == 1 && string.Equals(fit[0].Name, query, StringComparison.CurrentCultureIgnoreCase)))
        {
            CloseMentions();
            return;
        }

        mentionStart = at;
        MentionPart.ItemsSource = fit;
        MentionPart.SelectedIndex = 0;
        MentionPart.Visibility = Visibility.Visible;
    }

    private void CloseMentions()
    {
        mentionStart = -1;
        MentionPart.Visibility = Visibility.Collapsed;
    }

    /// Up, down and the keys that choose or close, while the list is open.
    private bool HandleMentionKey(VirtualKey key)
    {
        int count = (MentionPart.ItemsSource as IReadOnlyList<MentionCandidate>)?.Count ?? 0;
        switch (key)
        {
            case VirtualKey.Down when count > 0:
                MentionPart.SelectedIndex = (MentionPart.SelectedIndex + 1) % count;
                return true;
            case VirtualKey.Up when count > 0:
                MentionPart.SelectedIndex = (MentionPart.SelectedIndex + count - 1) % count;
                return true;
            case VirtualKey.Enter or VirtualKey.Tab when MentionPart.SelectedItem is MentionCandidate chosen:
                ChooseMention(chosen);
                return true;
            case VirtualKey.Escape:
                CloseMentions();
                return true;
            default:
                return false;
        }
    }

    private void OnMentionClicked(object sender, ItemClickEventArgs e)
    {
        if (e.ClickedItem is MentionCandidate chosen)
        {
            ChooseMention(chosen);
        }
    }

    /// Test channel: the list as it stands, or press its row by the text of the name and note.
    internal string MentionsForUiTest(string? choose)
    {
        // Text set by the channel leaves the caret at the start; a person's stands after what they typed.
        InputPart.SelectionStart = InputPart.Text.Length;
        UpdateMentions();
        if (MentionPart.ItemsSource is not IReadOnlyList<MentionCandidate> shown || MentionPart.Visibility != Visibility.Visible)
        {
            return "closed";
        }

        if (choose is not null && shown.FirstOrDefault(c => $"{c.Name} {c.Note}".Contains(choose, StringComparison.CurrentCultureIgnoreCase)) is { } row)
        {
            ChooseMention(row);
            return "chosen " + row.Account;
        }

        return string.Join(" | ", shown.Select(c => $"{c.Name} [{c.Note}]"));
    }

    private void ChooseMention(MentionCandidate chosen)
    {
        if (mentionStart < 0)
        {
            return;
        }

        string text = InputPart.Text ?? string.Empty;
        int end = Math.Min(InputPart.SelectionStart, text.Length);
        string inserted = $"@{chosen.Name} ";
        int start = mentionStart;
        int caret = start + inserted.Length;
        mentionsChosen.Add(chosen);
        CloseMentions();
        InputPart.Text = text[..start] + inserted + text[end..];
        InputPart.SelectionStart = caret;
        InputPart.Focus(FocusState.Programmatic);
    }

    public TextBox Input => InputPart;
    public Button SendButton => SendPart;
    public Button AttachButton => AttachPart;

    private void OnSendClicked(object sender, RoutedEventArgs e) => SendRequested?.Invoke(this, EventArgs.Empty);

    private void OnAttachClicked(object sender, RoutedEventArgs e) => AttachRequested?.Invoke(this, EventArgs.Empty);

    // ---- emoji ---------------------------------------------------------------------------------------

    private EmojiPanel? emojiPanel;

    private void OnEmojiOpening(object? sender, object e)
    {
        if (emojiPanel is null)
        {
            emojiPanel = new EmojiPanel();
            emojiPanel.Chosen += (_, emoji) => InsertAtCaret(emoji);
            EmojiFlyoutPart.Content = emojiPanel;
        }
    }

    // The panel stays open for the next one; the field takes the typing back when it closes.
    private void OnEmojiClosed(object? sender, object e) => InputPart.Focus(FocusState.Programmatic);

    private void InsertAtCaret(string emoji)
    {
        string text = InputPart.Text ?? string.Empty;
        int start = Math.Min(InputPart.SelectionStart, text.Length);
        int length = Math.Min(InputPart.SelectionLength, text.Length - start);
        InputPart.Text = text[..start] + emoji + text[(start + length)..];
        InputPart.SelectionStart = start + emoji.Length;
    }

    /// Test channel: the smiley opened, or an emoji from it pressed.
    internal string EmojiForUiTest(string? emoji)
    {
        if (emoji is null)
        {
            EmojiFlyoutPart.ShowAt(EmojiPart);
            return "open";
        }

        InsertAtCaret(emoji);
        EmojiFlyoutPart.Hide();
        return $"text={InputPart.Text}";
    }

    private void OnRootPreviewKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (Recording && e.Key == VirtualKey.Escape)
        {
            e.Handled = true;
            CancelVoice();
        }
        else if (e.Key == VirtualKey.Escape && ReplyPart.Visibility == Visibility.Visible)
        {
            // Esc drops the answer first, as its cross does; the next Esc leaves the box.
            e.Handled = true;
            ReplyDismissed?.Invoke(this, EventArgs.Empty);
        }
    }

    private void OnInputPreviewKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (MentionPart.Visibility == Visibility.Visible && HandleMentionKey(e.Key))
        {
            e.Handled = true;
            return;
        }

        if (e.Key != VirtualKey.Enter)
        {
            return;
        }

        bool shift = InputKeyboardSource.GetKeyStateForCurrentThread(VirtualKey.Shift).HasFlag(CoreVirtualKeyStates.Down);
        if (shift)
        {
            return; // a new line
        }

        e.Handled = true;
        if (SendPart.IsEnabled)
        {
            SendRequested?.Invoke(this, EventArgs.Empty);
        }
    }
}
