using System.Buffers;

namespace Omni.Windows.App.Features.Calls;

/// Buffers for a call's pictures, several megabytes each. A pool of their own: the process's shared one
/// keeps every buffer it ever gave out, so ~20 MB of pictures stayed after each call.
internal static class FrameBuffers
{
    private const int LargestPicture = 64 * 1024 * 1024;
    private const int KeptPerSize = 8;

    private static volatile ArrayPool<byte> pool = NewPool();

    internal static ArrayPool<byte> Pool => pool;

    /// The call is over: what the pool holds becomes garbage. A buffer still out may be returned to the new one.
    internal static void Forget() => pool = NewPool();

    private static ArrayPool<byte> NewPool() => ArrayPool<byte>.Create(LargestPicture, KeptPerSize);
}
