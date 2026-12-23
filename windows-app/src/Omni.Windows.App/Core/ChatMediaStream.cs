using System.Runtime.InteropServices.WindowsRuntime;
using Windows.Foundation;
using Windows.Storage.Streams;

namespace Omni.Windows.App.Core;

/// <summary>
/// The file of a message as a stream the system player reads, from any place, also while the file is
/// still downloading (docs/decisions/media-messages.md §7): the core reads what is here and asks the
/// sender first for what is not. A read waits for its bytes, and the player shows it is buffering.
/// The player clones it freely; <see cref="Close"/> on any of them ends them all.
/// </summary>
internal sealed partial class ChatMediaStream : IRandomAccessStream
{
    private readonly Source source;
    private ulong position;

    internal ChatMediaStream(ulong stream, long size)
        : this(new Source(stream, (ulong)Math.Max(0, size)), 0)
    {
    }

    private ChatMediaStream(Source source, ulong position)
    {
        this.source = source;
        this.position = position;
    }

    /// <summary>The core said the bytes will not come: not a fault of the file's format.</summary>
    internal bool IsLost => source.Lost;

    internal void Close() => source.Close();

    public bool CanRead => true;

    public bool CanWrite => false;

    public ulong Position => position;

    public ulong Size
    {
        get => source.Size;
        set => throw new NotSupportedException();
    }

    public void Seek(ulong position) => this.position = position;

    public IRandomAccessStream CloneStream() => new ChatMediaStream(source, 0);

    public IInputStream GetInputStreamAt(ulong position) => new ChatMediaStream(source, position);

    public IOutputStream GetOutputStreamAt(ulong position) => throw new NotSupportedException();

    public IAsyncOperationWithProgress<IBuffer, uint> ReadAsync(IBuffer buffer, uint count, InputStreamOptions options)
    {
        ulong at = position;
        int wanted = (int)Math.Min(Math.Min(count, buffer.Capacity), source.Size - Math.Min(at, source.Size));
        position = at + (ulong)wanted;
        return AsyncInfo.Run<IBuffer, uint>((cancelled, _) => Task.Run(
            () =>
            {
                byte[] bytes = new byte[wanted];
                int read = source.Read(at, bytes, cancelled);
                bytes.CopyTo(0, buffer, 0, read);
                buffer.Length = (uint)read;
                return buffer;
            },
            cancelled));
    }

    public IAsyncOperation<bool> FlushAsync() => throw new NotSupportedException();

    public IAsyncOperationWithProgress<uint, uint> WriteAsync(IBuffer buffer) => throw new NotSupportedException();

    // One of several clones going away ends nothing.
    public void Dispose()
    {
    }

    private sealed class Source(ulong stream, ulong size)
    {
        private volatile bool closed;

        internal ulong Size => size;

        internal bool Lost { get; private set; }

        internal void Close()
        {
            closed = true;
            NativeMethods.omni_media_stream_close(stream);
        }

        internal int Read(ulong at, byte[] into, CancellationToken cancelled)
        {
            int filled = 0;
            while (filled < into.Length)
            {
                cancelled.ThrowIfCancellationRequested();
                long read = NativeMethods.omni_media_stream_read(stream, at + (ulong)filled, into.AsSpan(filled));
                if (read == NativeMethods.MediaStreamNotYet)
                {
                    continue; // The core waited for them already.
                }

                if (read < 0)
                {
                    Lost |= !closed;
                    throw new IOException("the file is no longer coming");
                }

                if (read == 0)
                {
                    break;
                }

                filled += (int)read;
            }

            return filled;
        }
    }
}
