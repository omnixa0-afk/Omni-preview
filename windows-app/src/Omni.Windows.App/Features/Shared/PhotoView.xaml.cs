using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media.Imaging;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// One photo, wherever the chat shows one (a bubble, the draft above the composer). It draws
/// <see cref="LocalPath"/> when that file exists — its plaintext from the core, since Omni's storage is
/// encrypted at rest (<see cref="Core.MediaFiles"/>) — else <see cref="PreviewBase64"/> (the offer's
/// small JPEG). Either is decoded at <see cref="DecodeWidth"/> px — the memory a picture costs here is
/// bounded by where it is shown, never by what the file claims (media-messages.md §1).
/// </summary>
public sealed partial class PhotoView : UserControl
{
    public static readonly DependencyProperty LocalPathProperty = DependencyProperty.Register(
        nameof(LocalPath), typeof(string), typeof(PhotoView), new PropertyMetadata(null, (d, _) => ((PhotoView)d).ReloadSoon()));

    public static readonly DependencyProperty PreviewBase64Property = DependencyProperty.Register(
        nameof(PreviewBase64), typeof(string), typeof(PhotoView), new PropertyMetadata(null, (d, _) => ((PhotoView)d).ReloadSoon()));

    public static readonly DependencyProperty DecodeWidthProperty = DependencyProperty.Register(
        nameof(DecodeWidth), typeof(int), typeof(PhotoView), new PropertyMetadata(640, (d, _) => ((PhotoView)d).ReloadSoon()));

    private string? shownKey;
    private bool reloadQueued;

    public PhotoView()
    {
        InitializeComponent();
        // A row out of the tree lets its picture go, or the surface waits for a garbage collection the
        // small managed heap has no reason to run; back in the tree it decodes again.
        Unloaded += (_, _) =>
        {
            shownKey = null;
            ImagePart.Source = null;
        };
        Loaded += (_, _) => Reload();
    }

    public string? LocalPath
    {
        get => (string?)GetValue(LocalPathProperty);
        set => SetValue(LocalPathProperty, value);
    }

    public string? PreviewBase64
    {
        get => (string?)GetValue(PreviewBase64Property);
        set => SetValue(PreviewBase64Property, value);
    }

    public int DecodeWidth
    {
        get => (int)GetValue(DecodeWidthProperty);
        set => SetValue(DecodeWidthProperty, value);
    }

    public CornerRadius FrameCornerRadius
    {
        get => FramePart.CornerRadius;
        set => FramePart.CornerRadius = value;
    }

    /// A row taken for another message sets the size, the file and the preview one after another. In
    /// between they do not belong together (the old photo at the new row's width, 0 for a text), so the
    /// picture is loaded once, when all of them are set. Out of the tree nothing is: Loaded does it.
    /// docs/bugs/a-reused-chat-row-closed-the-app.md.
    private void ReloadSoon()
    {
        if (reloadQueued)
        {
            return;
        }

        reloadQueued = DispatcherQueue.TryEnqueue(() =>
        {
            reloadQueued = false;
            if (IsLoaded)
            {
                Reload();
            }
        });
    }

    private async void Reload()
    {
        string? path = LocalPath;
        string? preview = PreviewBase64;
        int width = DecodeWidth;
        bool useFile = !string.IsNullOrWhiteSpace(path) && File.Exists(path);
        string? key = width <= 0 ? null
            : useFile ? "file:" + path + ":" + width
            : preview is { Length: > 0 } ? "preview:" + preview.Length + ":" + preview.GetHashCode()
            : null;
        if (string.Equals(key, shownKey, StringComparison.Ordinal))
        {
            return;
        }

        shownKey = key;
        if (key is null)
        {
            ImagePart.Source = null;
            return;
        }

        BitmapImage? image = null;
        try
        {
            byte[]? bytes = useFile
                ? await Task.Run(() => Core.MediaFiles.ReadAllBytes(path!))
                : Convert.FromBase64String(preview!);
            image = bytes is null ? null : await Core.MediaFiles.DecodeAsync(bytes, width);
        }
        catch (Exception ex) when (ex is FormatException or IOException or UnauthorizedAccessException)
        {
            // A broken file or preview draws the empty frame; the bubble's caption still says what it is.
        }

        // Another picture may have been asked for meanwhile: this one is not it, drawn or not.
        if (string.Equals(key, shownKey, StringComparison.Ordinal))
        {
            ImagePart.Source = image;
        }
    }
}
