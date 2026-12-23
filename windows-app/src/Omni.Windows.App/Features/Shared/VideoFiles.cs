using System.Runtime.InteropServices.WindowsRuntime;
using Omni.Windows.App.Core;
using Windows.Storage;
using Windows.Storage.FileProperties;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// What a picked video says of itself for the chat to show it (docs/decisions/media-messages.md §7):
/// its size, its length, a frame. The file itself goes as it is. A file Windows can say no size or
/// length of goes as a file.
/// </summary>
internal static class VideoFiles
{
    private static readonly string[] Extensions = [".mp4", ".m4v", ".mov", ".mkv", ".webm", ".avi", ".wmv", ".3gp"];

    /// <summary>A file Windows is slow to look into (a network folder) goes as a file rather than hold the send.</summary>
    private static readonly TimeSpan LookFor = TimeSpan.FromSeconds(8);

    internal static bool IsVideoName(string? fileName)
        => Extensions.Contains(Path.GetExtension(fileName ?? string.Empty), StringComparer.OrdinalIgnoreCase);

    internal static async Task<AttachmentPresentation?> DescribeAsync(string path)
    {
        try
        {
            return await LookAsync(path).WaitAsync(LookFor);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("video/describe", "look into the file", ex);
            return null;
        }
    }

    private static async Task<AttachmentPresentation?> LookAsync(string path)
    {
        StorageFile file = await StorageFile.GetFileFromPathAsync(path);
        VideoProperties video = await file.Properties.GetVideoPropertiesAsync();
        if (video.Width == 0 || video.Height == 0 || video.Duration < TimeSpan.FromMilliseconds(1) || video.Duration.TotalMilliseconds > int.MaxValue)
        {
            return null;
        }

        // A phone's film lies on its side with a word on how to turn it.
        bool turned = video.Orientation is VideoOrientation.Rotate90 or VideoOrientation.Rotate270;
        return new AttachmentPresentation(
            "video",
            (int)(turned ? video.Height : video.Width),
            (int)(turned ? video.Width : video.Height),
            await FrameAsync(file),
            (int)video.Duration.TotalMilliseconds);
    }

    // The frame Explorer shows; the core makes the small preview of it.
    private static async Task<string?> FrameAsync(StorageFile file)
    {
        using StorageItemThumbnail? frame = await file.GetThumbnailAsync(ThumbnailMode.SingleItem, 320, ThumbnailOptions.UseCurrentScale);
        if (frame is not { Type: ThumbnailType.Image, Size: > 0 and < 16 * 1024 * 1024 })
        {
            return null;
        }

        byte[] bytes = new byte[frame.Size];
        var read = await frame.ReadAsync(bytes.AsBuffer(), (uint)bytes.Length, global::Windows.Storage.Streams.InputStreamOptions.None);
        return Convert.ToBase64String(bytes, 0, (int)read.Length);
    }
}
