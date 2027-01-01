using Microsoft.UI.Xaml.Media.Imaging;
using Windows.Storage.Streams;

namespace Omni.Windows.App.Core;

/// <summary>
/// How every place that shows a picture gets its bytes. Files in Omni's own storage are encrypted at
/// rest (docs/decisions/db-at-rest-encryption.md, «Вложения»): a photo is decoded from the plaintext
/// the core hands over, never from its path, and an outside program gets a plain copy.
/// </summary>
internal static class MediaFiles
{
    private static RustBridge? bridge;

    internal static void Attach(RustBridge rustBridge) => bridge = rustBridge;

    /// <summary>The file's plaintext, or null when it cannot be read (gone, broken, too big).</summary>
    internal static byte[]? ReadAllBytes(string path)
    {
        if (bridge is { IsInitialized: true } core)
        {
            try
            {
                return core.ReadMediaFile(path);
            }
            catch (InvalidOperationException)
            {
                // The core said why (the bridge wrote the diagnostic): the picture draws as empty.
                return null;
            }
        }

        // Before the core is up only plain files exist to show (a picked picture, a draft).
        return File.Exists(path) ? File.ReadAllBytes(path) : null;
    }

    /// <summary>A voice message's packets and length; the core checks the file on the way.</summary>
    internal static (byte[] Packets, int DurationMs) ReadVoice(string path)
        => bridge is { IsInitialized: true } core
            ? core.ReadVoiceFile(path)
            : throw new InvalidOperationException("the core is not up");

    /// <summary>A video message's recording into a file; the core checks it on the way.</summary>
    internal static string StageVideoNote(byte[] video, byte[] preview)
        => bridge is { IsInitialized: true } core
            ? core.StageVideoNote(video, preview)
            : throw new InvalidOperationException("the core is not up");

    /// <summary>A path an outside program can open the file at.</summary>
    internal static string OpenablePath(string path, string fileName)
        => bridge is { IsInitialized: true } core ? core.OpenMediaFileCopy(path, fileName) : path;

    /// <summary>The picture on the clipboard — its plaintext: a file in Omni's storage is encrypted at rest.</summary>
    internal static async Task CopyPictureAsync(string path)
    {
        try
        {
            if (await Task.Run(() => ReadAllBytes(path)) is not { } bytes)
            {
                return;
            }

            global::Windows.ApplicationModel.DataTransfer.DataPackage package = new();
            package.SetBitmap(RandomAccessStreamReference.CreateFromStream(await ToStreamAsync(bytes)));
            global::Windows.ApplicationModel.DataTransfer.Clipboard.SetContent(package);
            global::Windows.ApplicationModel.DataTransfer.Clipboard.Flush();
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or System.Runtime.InteropServices.COMException)
        {
            // The picture went from the disk, or another program holds the clipboard: nothing copied.
        }
    }

    /// <summary>The picture decoded <paramref name="width"/> px wide, or null when it cannot be: a picture
    /// is never worth the app, and a contact chooses what is in it.</summary>
    internal static async Task<BitmapImage?> DecodeAsync(byte[] bytes, int width)
    {
        try
        {
            using InMemoryRandomAccessStream stream = await ToStreamAsync(bytes);
            try
            {
                BitmapImage image = new() { DecodePixelWidth = width };
                await image.SetSourceAsync(stream);
                return image;
            }
            catch (ArgumentException)
            {
                // A strip (3000×4) comes out less than a pixel high at that width, which Windows refuses.
                // At its own size it is small for the same reason.
                BitmapImage image = new();
                stream.Seek(0);
                await image.SetSourceAsync(stream);
                return image;
            }
        }
        catch (Exception ex) when (ex is System.Runtime.InteropServices.COMException or ArgumentException)
        {
            AppTrace.Write("ui/picture", $"not drawn: 0x{ex.HResult:x8}, {bytes.Length} bytes at {width} px");
            return null;
        }
    }

    /// <summary>The bytes as a stream a <c>BitmapImage</c> or the clipboard takes.</summary>
    internal static async Task<InMemoryRandomAccessStream> ToStreamAsync(byte[] bytes)
    {
        InMemoryRandomAccessStream stream = new();
        using (DataWriter writer = new(stream))
        {
            writer.WriteBytes(bytes);
            await writer.StoreAsync();
            writer.DetachStream();
        }

        stream.Seek(0);
        return stream;
    }
}
